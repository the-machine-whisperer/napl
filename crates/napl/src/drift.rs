//! Deterministic drift: what moved between the committed record and the working
//! tree, without judging whether a sentence is still true.
//!
//! Level d0 is bytes: a file is not the one the module's last landing saw. Level
//! d1 is references: a claim whose lines no fingerprint carried, a sentence no
//! code answers to, changed code no sentence claims, and a satisfied spec section
//! whose text moved. Everything here is derived at read time and nothing new is
//! stored. A generated module's unexplained change is read from the whole history,
//! so a later landing does not hide it. A finding never says which side is wrong:
//! that is a person's call.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use napl_store::hash::content_hash;
use napl_store::store_blocks::{segment, BlockIndex, SEG_VERSION};
use napl_store::store_diff::{
    self, build_bundle, diff_prompt, Bundle, ChangedBlock, OwnershipEntry,
};
use napl_store::store_hash::ObjectKind;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_tree::{diff_trees, Tree, TreeChange};
use serde_json::{json, Map, Value};

use crate::attribution::{self, code_drifted, Entry};
use crate::canon::canonical_bytes;
use crate::cli::{
    flag, resolve_workspace, usage, value, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::compile::head_states;
use crate::disk::{self, Store};
use crate::error::Result;
use crate::kinds::{self, ModuleKind};
use crate::objects::{
    empty_module_state, event_transition, read_module_state, snapshot_event, ModuleState,
};
use crate::porcelain::causal_order;
use crate::reanchor::{file_hash_hex, follow, Tracked};
use crate::source::SourceModule;
use crate::store_view::{
    flatten_tree, get_blob, get_json, has_object, hex_sha256, load_tree_objects, ObjectSource,
};
use crate::trees::empty_tree_hash;
use crate::workspace::{covered_files, discover_sources, read_listed};

const FLAGS: &[FlagSpec] = &[
    value(
        "--hunks",
        "`-` reads `git diff --unified=0` on stdin and keeps only the uncovered changes inside its hunks",
    ),
    value("--module", "report one module's findings instead of the workspace's"),
    WORKSPACE_FLAG,
];

/// The command table the drift module contributes to the derived registry.
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "drift",
        example: "napl drift --module refunds",
        summary: "report what moved between the committed claims and the working tree, as findings and never as a verdict",
        usage: "napl drift [--module <name>] [--hunks -]",
        flags: FLAGS,
        passthrough: false,
        run: run_drift,
    }]
}

/// `napl drift`: the I-08 report, narrowed as asked. Findings are warnings, so
/// the exit code is 0 whatever they say.
fn run_drift(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let only = flag(args, "--module")?;
    let diff = match flag(args, "--hunks")?.as_deref() {
        None => None,
        Some("-") => {
            let mut diff = String::new();
            std::io::stdin()
                .read_to_string(&mut diff)
                .map_err(|err| usage(&format!("--hunks - could not read a diff on stdin: {err}")))?;
            Some(diff)
        }
        Some(other) => {
            return Err(usage(&format!(
                "--hunks takes `-` and reads the diff on stdin, as in git diff --unified=0 main...HEAD | napl drift --hunks -; {other:?} is not `-`"
            )))
        }
    };
    if let Some(module) = &only {
        let known = discover_sources(&workspace)?;
        if !known.iter().any(|source| &source.module == module) {
            return Err(usage(&format!("no module is named {module:?}")));
        }
    }
    let mut report = report(&workspace)?;
    let mut findings = report["findings"].as_array().cloned().unwrap_or_default();
    if let Some(module) = &only {
        findings.retain(|finding| finding["module"].as_str() == Some(module));
    }
    if let Some(diff) = &diff {
        findings = cut_to_diff(&workspace, findings, diff);
    }
    report["findings"] = Value::Array(findings);
    Ok(CliResult {
        stdout: canonical_bytes(&report),
        exit_code: 0,
    })
}

/// The findings as a `git diff --unified=0` cuts them: an uncovered change keeps
/// only the lines the diff touched.
pub fn cut_to_diff(workspace: &Path, findings: Vec<Value>, diff: &str) -> Vec<Value> {
    let hunks = parse_hunks(diff, &repository_prefix(workspace));
    findings
        .into_iter()
        .flat_map(|finding| within_hunks(finding, &hunks))
        .collect()
}

/// The kinds of finding, each with its level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Byte,
    StaleRef,
    OrphanSentence,
    UncoveredChange,
    SatisfiesStale,
}

impl Kind {
    fn wire(self) -> (&'static str, &'static str) {
        match self {
            Kind::Byte => ("d0", "byte"),
            Kind::StaleRef => ("d1", "stale-ref"),
            Kind::OrphanSentence => ("d1", "orphan-sentence"),
            Kind::UncoveredChange => ("d1", "uncovered-change"),
            Kind::SatisfiesStale => ("d1", "satisfies-stale"),
        }
    }
}

/// One finding before it is spelled. The order of the fields is the order of the
/// report.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    module: String,
    kind: Kind,
    path: Option<String>,
    lines: Option<(u32, u32)>,
    sentence: Option<String>,
    /// How many covered lines are gone after `lines`, 0 when it names changed ones.
    deleted: u32,
    /// The transition of the landing that opened a generated module's finding.
    opened_by: Option<String>,
}

impl Finding {
    fn json(&self) -> Value {
        let (level, name) = self.kind.wire();
        let mut out = Map::new();
        out.insert("level".into(), json!(level));
        out.insert("module".into(), json!(self.module));
        out.insert("type".into(), json!(name));
        if let Some(path) = &self.path {
            out.insert("path".into(), json!(path));
        }
        if let Some(lines) = self.lines {
            out.insert("lines".into(), json!(lines));
        }
        if let Some(sentence) = &self.sentence {
            out.insert("sentence".into(), json!(sentence));
        }
        if self.deleted > 0 {
            out.insert("deleted".into(), json!(self.deleted));
        }
        if let Some(opened_by) = &self.opened_by {
            out.insert("openedBy".into(), json!(opened_by));
        }
        identified(Value::Object(out))
    }
}

/// Name a finding after its own content, so the same finding keeps its id across
/// runs and machines. Where it came from is no part of what it says.
fn identified(mut finding: Value) -> Value {
    let opened_by = finding.as_object_mut().and_then(|members| {
        members.remove("id");
        members.remove("openedBy")
    });
    let id = content_hash(&String::from_utf8_lossy(&canonical_bytes(&finding)))[..16].to_string();
    finding["id"] = json!(id);
    if let Some(opened_by) = opened_by {
        finding["openedBy"] = opened_by;
    }
    finding
}

/// The drift report of a workspace: `{head, findings}`, findings in module order.
pub fn report(workspace: &Path) -> Result<Value> {
    report_over(workspace, || discover_sources(workspace).map(Cow::Owned))
}

/// [`report`] for a caller that has discovered the workspace's prompts already.
pub(crate) fn report_of(workspace: &Path, sources: &[SourceModule]) -> Result<Value> {
    report_over(workspace, || Ok(Cow::Borrowed(sources)))
}

/// The report, over the sources `discover` answers. It is asked only where there
/// is a head to compare them with.
fn report_over<'a>(
    workspace: &Path,
    discover: impl FnOnce() -> Result<Cow<'a, [SourceModule]>>,
) -> Result<Value> {
    let store = disk::remembering(workspace);
    let Some(head) = store.head()? else {
        return Ok(json!({"findings": [], "head": Value::Null}));
    };
    let states = head_states(&store, Some(&head))?;
    let sources = discover()?;
    let mut findings: BTreeSet<Finding> = BTreeSet::new();
    let history = history_of(&store, &head, &sources, &states)?;
    for source in sources.iter() {
        if source.kind == ModuleKind::Generated {
            for target in &source.targets {
                let key = (target.clone(), source.module.clone());
                if let Some(state) = states.get(&key) {
                    let state = read_module_state(&store, state)?;
                    generated_findings(
                        workspace,
                        &store,
                        source,
                        &state,
                        history.get(&key),
                        &mut findings,
                    )?;
                    satisfies_findings(
                        workspace,
                        &sources,
                        source,
                        &history
                            .get(&key)
                            .map(|landed| landed.satisfied.clone())
                            .unwrap_or_default(),
                        &mut findings,
                    );
                }
            }
        } else if let Some(recorded) =
            kinds::recorded(&store, &states, source.kind, &source.module)?
        {
            if source.kind == ModuleKind::Anchored
                && !anchored_findings(workspace, &store, source, &recorded, &mut findings)?
            {
                continue;
            }
            satisfies_findings(
                workspace,
                &sources,
                source,
                &recorded.satisfies,
                &mut findings,
            );
        }
    }
    let findings: Vec<Value> = findings.iter().map(Finding::json).collect();
    Ok(json!({"findings": findings, "head": head}))
}

fn finding_at(
    source: &SourceModule,
    kind: Kind,
    path: &str,
    lines: Option<(u32, u32)>,
    sentence: Option<String>,
) -> Finding {
    Finding {
        module: source.module.clone(),
        kind,
        path: Some(path.to_string()),
        lines,
        sentence,
        deleted: 0,
        opened_by: None,
    }
}

fn anchored_findings(
    workspace: &Path,
    store: &Store,
    source: &SourceModule,
    recorded: &kinds::Recorded,
    findings: &mut BTreeSet<Finding>,
) -> Result<bool> {
    let Some(text) = read_listed(&workspace.join(&source.path))? else {
        return Ok(false);
    };
    let current = covered_files(workspace, &source.covers)?;
    let observed = kinds::observe(store, &source.path, &text, &current, recorded)?;
    let mut push = |kind: Kind, path: &str, lines: Option<(u32, u32)>, sentence: Option<String>| {
        findings.insert(finding_at(source, kind, path, lines, sentence));
    };
    let named = |reference: &str| Some(format!("{}#{reference}", source.module));
    for path in observed.moved.keys() {
        if recorded.coverage.contains_key(path) {
            push(Kind::Byte, path, None, None);
        }
    }
    for (path, runs) in &observed.unexplained {
        for lines in runs {
            push(Kind::UncoveredChange, path, *lines, None);
        }
    }
    for (path, gaps) in &observed.deleted {
        for (line, count) in gaps {
            findings.insert(Finding {
                module: source.module.clone(),
                kind: Kind::UncoveredChange,
                path: Some(path.clone()),
                lines: Some((*line, *line)),
                sentence: None,
                deleted: *count,
                opened_by: None,
            });
        }
    }
    let mut push = |kind: Kind, path: &str, lines: Option<(u32, u32)>, sentence: Option<String>| {
        findings.insert(finding_at(source, kind, path, lines, sentence));
    };
    for claim in &observed.claims {
        if let (Some(at), None) = (claim.statement, &claim.place) {
            push(
                Kind::StaleRef,
                &claim.recorded.path,
                claim.recorded.lines,
                named(&observed.statements[at].reference),
            );
        }
    }
    let answered: BTreeSet<&str> = observed
        .live()
        .map(|(statement, _)| statement.reference.as_str())
        .collect();
    for statement in &observed.statements {
        if !answered.contains(statement.reference.as_str()) {
            push(
                Kind::OrphanSentence,
                &source.path,
                Some(statement.lines),
                named(&statement.reference),
            );
        }
    }
    Ok(true)
}

/// Report each satisfied section whose text is not the one the module last landed
/// against. A section that no longer resolves has moved too.
fn satisfies_findings(
    workspace: &Path,
    sources: &[SourceModule],
    source: &SourceModule,
    landed: &BTreeMap<String, Option<String>>,
    findings: &mut BTreeSet<Finding>,
) {
    for reference in &source.satisfies {
        let now = kinds::satisfied_section(workspace, sources, reference);
        let was = landed.get(reference).cloned().flatten();
        let holds = matches!((&now, &was), (Some((_, hash, _)), Some(was)) if hash == was);
        if holds {
            continue;
        }
        findings.insert(Finding {
            module: source.module.clone(),
            kind: Kind::SatisfiesStale,
            path: now.as_ref().map(|(spec, _, _)| spec.path.clone()),
            lines: now.as_ref().map(|(_, _, lines)| *lines),
            sentence: Some(reference.clone()),
            deleted: 0,
            opened_by: None,
        });
    }
}

fn generated_findings(
    workspace: &Path,
    store: &Store,
    source: &SourceModule,
    state: &ModuleState,
    landed: Option<&Landed>,
    findings: &mut BTreeSet<Finding>,
) -> Result<()> {
    for (path, opened_by) in landed.into_iter().flat_map(|landed| &landed.open) {
        findings.insert(Finding {
            opened_by: opened_by.clone(),
            ..finding_at(source, Kind::UncoveredChange, path, None, None)
        });
    }
    let mut push = |kind: Kind, path: &str, lines: Option<(u32, u32)>, sentence: Option<String>| {
        findings.insert(finding_at(source, kind, path, lines, sentence));
    };
    if !has_object(store, &state.output_tree) {
        return Ok(());
    }
    let owned = flatten_tree(store, &state.output_tree)?;
    let mut hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut current: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, (blob, _)) in &owned {
        let bytes = std::fs::read(workspace.join(path)).ok();
        if !code_drifted(Some(blob), bytes.as_deref()) {
            continue;
        }
        push(Kind::Byte, path, None, None);
        hashes.insert(path.clone(), file_hash_hex(&get_blob(store, blob)?));
        current.insert(path.clone(), bytes.unwrap_or_default());
    }
    if !current.is_empty() {
        let entries = attribution_entries(store, state)?;
        let ranged: Vec<(&Entry, Tracked)> = entries
            .iter()
            .filter(|entry| !entry.whole_file && entry.code_hash.is_none())
            .filter_map(|entry| {
                let path = entry
                    .file
                    .clone()
                    .filter(|path| current.contains_key(path))?;
                Some((
                    entry,
                    Tracked {
                        path,
                        lines: Some((entry.line_start, entry.line_end)),
                    },
                ))
            })
            .collect();
        let tracked: Vec<Tracked> = ranged.iter().map(|(_, claim)| claim.clone()).collect();
        let load = |path: &str| {
            Ok(LineMap::from_bytes(
                &get_blob(store, &owned[path].0)?,
                Syntax::of_path(path),
            ))
        };
        let followed = follow(&hashes, &load, &current, &tracked)?;
        for ((entry, claim), place) in ranged.iter().zip(&followed.placed) {
            if place.is_none() {
                push(
                    Kind::StaleRef,
                    &claim.path,
                    claim.lines,
                    claiming_sentence(store, state, source, entry)?,
                );
            }
        }
    }
    Ok(())
}

fn attribution_entries(store: &Store, state: &ModuleState) -> Result<Vec<Entry>> {
    let Some(recorded) = &state.attribution else {
        return Ok(Vec::new());
    };
    if !has_object(store, &recorded.record) {
        return Ok(Vec::new());
    }
    let bytes = get_blob(store, &recorded.record)?;
    Ok(attribution::parse(&String::from_utf8_lossy(&bytes))
        .map(|record| record.entries)
        .unwrap_or_default())
}

/// The one committed sentence an attribution entry names, when its prompt range
/// holds exactly one. A range over several names none of them.
fn claiming_sentence(
    store: &Store,
    state: &ModuleState,
    source: &SourceModule,
    entry: &Entry,
) -> Result<Option<String>> {
    let Some(prompt) = state
        .prompt
        .as_ref()
        .filter(|prompt| has_object(store, prompt))
    else {
        return Ok(None);
    };
    let text = crate::staging::committed_prompt(store, prompt, &source.module)?;
    let spoken = kinds::statements(&source.path, &text)?;
    let mut inside = spoken.iter().filter(|statement| {
        let (first, last) = statement.body_lines;
        !entry.whole_prompt && first <= entry.prompt_end && entry.prompt_start <= last
    });
    Ok(match (inside.next(), inside.next()) {
        (Some(only), None) => Some(format!("{}#{}", source.module, only.reference)),
        _ => None,
    })
}

/// What history says of one generated module.
#[derive(Debug, Clone, Default)]
struct Landed {
    /// Each satisfied section's hash in the spec prompts committed by then.
    satisfied: BTreeMap<String, Option<String>>,
    /// Each file still unexplained, with the transition that opened it where
    /// history can say.
    open: Vec<(String, Option<String>)>,
}

/// A module by target and name.
type Key = (String, String);

/// The bytes of one changed file before and after, as blob names, `None` where
/// the module does not hold the file.
type Moved = (Option<String>, Option<String>);

/// The unexplained changes of one generated module as of one event, and the
/// ones this line of history has closed.
#[derive(Debug, Clone, Default)]
struct Ledger {
    open: BTreeMap<String, Unexplained>,
    closed: BTreeSet<Closed>,
    /// The files a landing that could not be judged changed, whose next finding
    /// may be older than the landing that shows it.
    unjudged: BTreeSet<String>,
}

/// One file holding a change no sentence explains: its bytes before the change,
/// its bytes now, `None` once it is given up, every value the finding has stood
/// for, and the landing that opened it where history can say.
#[derive(Debug, Clone)]
struct Unexplained {
    before: Option<String>,
    now: Option<String>,
    seen: BTreeSet<Option<String>>,
    opened: Option<Opener>,
}

/// A landing as the one that opened a finding, ordered by how far into the
/// history it is and then by the name of its transition, so every clone picks
/// the same one of two.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Opener {
    depth: usize,
    transition: String,
}

/// One closing of a finding: the landing that did it and the bytes it closed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Closed {
    event: String,
    path: String,
    seen: BTreeSet<Option<String>>,
}

type Ledgers = BTreeMap<Key, Rc<Ledger>>;

/// The given-up paths a module holds, of those a finding can stand on.
type Held = BTreeSet<(String, Key)>;

/// One event of the history, in causal order, with what it landed.
struct Step {
    event: String,
    at: Opener,
    parents: Vec<usize>,
    landing: Option<Landing>,
    /// The module of the transition with its state before and after.
    went: Option<(Key, String, String)>,
}

/// The files a landing only moved, old path to new.
type Moves = BTreeMap<String, String>;

/// The files that changed owner in one act, as `add --take` records it: the
/// giving module's transition is of kind `handed-over` and its read set names
/// the taking module's.
#[derive(Default)]
struct HandOvers {
    givers: BTreeSet<Key>,
    /// By the giving transition: the module each file went to.
    gave: BTreeMap<String, BTreeMap<String, Key>>,
    /// By the taking transition: each file with the bytes it came with.
    took: BTreeMap<String, BTreeMap<String, String>>,
}

/// A transition as history holds it: its event, its name and its body.
type Listed = (String, String, Value);

fn key_of(transition: &Value) -> Key {
    let member = |name: &str| transition[name].as_str().unwrap_or_default().to_string();
    (member("target"), member("module"))
}

/// One landing of a generated module. `states` is `None` where it ends the
/// module; a landing the store cannot read is no landing at all. A file it only
/// moved is among `moves` and not among `changes`, one it gave to another module
/// is among `handed`, and `arrived` has the bytes each path got that no change
/// of its own made.
struct Landing {
    key: Key,
    states: Option<(Rc<ModuleState>, Rc<ModuleState>)>,
    changes: BTreeMap<String, Moved>,
    moves: Moves,
    arrived: BTreeMap<String, String>,
    handed: BTreeMap<String, Key>,
}

/// What an event later on every line to the head already decides for an earlier
/// one.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Later {
    Retired(Key),
    Decided(Key, String),
}

struct History {
    steps: Vec<Step>,
    head: Vec<usize>,
    landed: BTreeMap<Key, Landed>,
}

/// The last landing of every generated module and what is still unexplained in
/// it. A first pass reads the trees each landing moved, a second judges, newest
/// first, the changes that can still be open at the head, and a third replays
/// the history beside the modules that hold what another gave up. The files left
/// standing are then judged further back, for the landing that opened them.
fn generated_history(
    store: &Store,
    head: &str,
    sources: &[SourceModule],
    states: &BTreeMap<Key, String>,
) -> Result<BTreeMap<Key, Landed>> {
    let generated: BTreeMap<&str, &SourceModule> = sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Generated)
        .map(|source| (source.module.as_str(), source))
        .collect();
    if generated.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut reader = Reader::over(store);
    let history = read_history(&mut reader, head, &generated, states)?;
    let mut opened = openings(&mut reader, &history, states, None);
    let holdings = reader.holdings(&history, &opened);
    let mut ledgers = replay(&mut reader, &history, &opened, &holdings);
    let standing: BTreeSet<(&Key, &str)> = ledgers
        .iter()
        .flat_map(|(key, ledger)| ledger.open.keys().map(move |path| (key, path.as_str())))
        .collect();
    if !standing.is_empty() {
        let earlier = openings(&mut reader, &history, states, Some(&standing));
        let mut more = false;
        for (known, found) in opened.iter_mut().zip(earlier) {
            for path in found {
                more |= known.insert(path);
            }
        }
        if more {
            let holdings = reader.holdings(&history, &opened);
            ledgers = replay(&mut reader, &history, &opened, &holdings);
        }
    }
    let mut landed = history.landed;
    for (key, one) in &mut landed {
        one.open = ledgers
            .get(key)
            .into_iter()
            .flat_map(|ledger| &ledger.open)
            .map(|(path, open)| {
                let opened = open.opened.as_ref().map(|at| at.transition.clone());
                (path.clone(), opened)
            })
            .collect();
    }
    Ok(landed)
}

/// The last history read of each workspace by this process, so that a later
/// report does not read it again while nothing it was read from has changed.
static READ_BEFORE: Mutex<BTreeMap<PathBuf, Arc<Read>>> = Mutex::new(BTreeMap::new());

/// One history and all it was computed from: the head, what the generated
/// modules' prompts declare they satisfy, and every answer the store gave.
struct Read {
    head: String,
    declared: Vec<(String, Vec<String>)>,
    witness: disk::Witness,
    landed: Arc<BTreeMap<Key, Landed>>,
}

/// [`generated_history`], or the one this process read before where the head and
/// the declarations are the same and the store answers as it did. The working
/// tree is no part of history and is compared with it on every report.
fn history_of(
    store: &Store,
    head: &str,
    sources: &[SourceModule],
    states: &BTreeMap<Key, String>,
) -> Result<Arc<BTreeMap<Key, Landed>>> {
    let declared: Vec<(String, Vec<String>)> = sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Generated)
        .map(|source| (source.module.clone(), source.satisfies.clone()))
        .collect();
    let read_before = || READ_BEFORE.lock().unwrap_or_else(PoisonError::into_inner);
    let before = read_before().get(&store.workspace).cloned();
    if let Some(before) = before {
        if before.head == head && before.declared == declared && store.bears_out(&before.witness) {
            return Ok(Arc::clone(&before.landed));
        }
        read_before().remove(&store.workspace);
    }
    let landed = Arc::new(generated_history(store, head, sources, states)?);
    if let Some(witness) = store.witness() {
        let read = Read {
            head: head.to_string(),
            declared,
            witness,
            landed: Arc::clone(&landed),
        };
        read_before().insert(store.workspace.clone(), Arc::new(read));
    }
    Ok(landed)
}

/// Every event behind the head with what it landed. A generated state records no
/// section hash, so what a module last landed against is the spec prompt history
/// had reached at that transition.
fn read_history(
    reader: &mut Reader,
    head: &str,
    generated: &BTreeMap<&str, &SourceModule>,
    states: &BTreeMap<Key, String>,
) -> Result<History> {
    let store = reader.store;
    let mut specs: BTreeMap<String, String> = BTreeMap::new();
    let mut landed: BTreeMap<Key, Landed> = BTreeMap::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut stands: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut transitions: Vec<Listed> = Vec::new();
    for event in causal_order(store, head)? {
        let name = event_transition(store, &event)?;
        let body = get_json(store, &name, ObjectKind::Transition).unwrap_or_default();
        transitions.push((event, name, body));
    }
    let hands = reader.hand_overs(&transitions);
    for (event, name, transition) in transitions {
        let mut parents = Vec::new();
        for parent in parents_of(store, &event)? {
            parents.extend(standing_for(store, &mut stands, &parent)?);
        }
        let module = transition["module"].as_str().unwrap_or_default();
        let target = transition["target"].as_str().unwrap_or_default();
        let base = transition["baseStateKey"].as_str().unwrap_or_default();
        let new = transition["newState"].as_str().unwrap_or_default();
        let mut landing = None;
        let mut went = None;
        if target == ModuleKind::Spec.as_str() {
            match transition["prompt"].as_str() {
                Some(prompt) => specs.insert(module.to_string(), prompt.to_string()),
                None => specs.remove(module),
            };
        } else if !module.is_empty() {
            let key = (target.to_string(), module.to_string());
            went = Some((key.clone(), base.to_string(), new.to_string()));
            if let Some(source) = generated.get(module) {
                let mut satisfied: BTreeMap<String, Option<String>> = BTreeMap::new();
                for reference in &source.satisfies {
                    let hash = match reference
                        .split_once('#')
                        .and_then(|(spec, anchor)| Some((specs.get(spec)?, anchor)))
                    {
                        Some((prompt, anchor)) => {
                            let text = crate::staging::committed_prompt(store, prompt, module)?;
                            kinds::section_hash(&text, anchor).map(|(hash, _)| hash)
                        }
                        None => None,
                    };
                    satisfied.insert(reference.clone(), hash);
                }
                landed.entry(key.clone()).or_default().satisfied = satisfied;
            }
            let read = generated.contains_key(module) && states.contains_key(&key)
                || hands.givers.contains(&key);
            if target != ModuleKind::Anchored.as_str() && read {
                landing = reader.landing(key, base, new, &name, &hands);
            }
        }
        let depth = parents
            .iter()
            .map(|parent: &usize| steps[*parent].at.depth + 1)
            .max()
            .unwrap_or_default();
        stands.insert(event.clone(), vec![steps.len()]);
        steps.push(Step {
            event,
            at: Opener {
                depth,
                transition: name,
            },
            parents,
            landing,
            went,
        });
    }
    let head = standing_for(store, &mut stands, &snapshot_event(store, head)?)?;
    Ok(History {
        steps,
        head,
        landed,
    })
}

fn parents_of(store: &Store, event: &str) -> Result<Vec<String>> {
    Ok(get_json(store, event, ObjectKind::Event)?["parents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|parent| parent.as_str().map(str::to_string))
        .collect())
}

/// The listed events an event stands for: itself, or its parents' where the
/// causal order passes over it, as it does a migration.
fn standing_for(
    store: &Store,
    stands: &mut BTreeMap<String, Vec<usize>>,
    event: &str,
) -> Result<Vec<usize>> {
    if let Some(known) = stands.get(event) {
        return Ok(known.clone());
    }
    let mut out = Vec::new();
    for parent in parents_of(store, event)? {
        out.extend(standing_for(store, stands, &parent)?);
    }
    stands.insert(event.to_string(), out.clone());
    Ok(out)
}

/// The changed files each landing leaves unexplained, read newest first and only
/// for the files whose answer at the head is still open: the ones held there and
/// the ones given up. A change a changed block owns decides everything before it.
/// So does an unexplained one, unless the head stands at bytes, or at no file,
/// that an earlier change replaced, which a later landing may have restored.
/// Given the files already found standing, only they are judged, and back to the
/// last change a block owned, because the earliest open change is the one a
/// finding came from. A moved file is asked about under every path a move ties to
/// it.
fn openings(
    reader: &mut Reader,
    history: &History,
    states: &BTreeMap<Key, String>,
    standing: Option<&BTreeSet<(&Key, &str)>>,
) -> Vec<BTreeSet<String>> {
    let head = reader.head_files(states);
    let mut tied: Tied = BTreeMap::new();
    let mut replaced: BTreeMap<(&Key, &str), BTreeSet<Option<&str>>> = BTreeMap::new();
    for landing in history
        .steps
        .iter()
        .filter_map(|step| step.landing.as_ref())
    {
        for (from, to) in &landing.moves {
            for (one, other) in [(from, to), (to, from)] {
                tied.entry((&landing.key, one.as_str()))
                    .or_default()
                    .push(other);
            }
        }
        for (path, (before, _)) in &landing.changes {
            replaced
                .entry((&landing.key, path.as_str()))
                .or_default()
                .insert(before.as_deref());
        }
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); history.steps.len()];
    for (at, step) in history.steps.iter().enumerate() {
        for parent in &step.parents {
            children[*parent].push(at);
        }
    }
    let handed: BTreeSet<&str> = history
        .steps
        .iter()
        .filter_map(|step| step.landing.as_ref())
        .flat_map(|landing| landing.handed.keys().map(String::as_str))
        .collect();
    let mut given: BTreeSet<(&Key, &str)> = BTreeSet::new();
    let mut out: Vec<BTreeSet<String>> = vec![BTreeSet::new(); history.steps.len()];
    let mut known: Vec<Rc<BTreeSet<Later>>> = vec![Rc::default(); history.steps.len()];
    for (at, step) in history.steps.iter().enumerate().rev() {
        let mut later = match children[at].split_first() {
            None => Rc::default(),
            Some((first, rest)) => rest.iter().fold(known[*first].clone(), |held, child| {
                Rc::new(held.intersection(&known[*child]).cloned().collect())
            }),
        };
        if let Some(landing) = &step.landing {
            let key = &landing.key;
            let files = head.get(key).and_then(Option::as_ref);
            match &landing.states {
                None => {
                    Rc::make_mut(&mut later).insert(Later::Retired(key.clone()));
                }
                Some((base, new)) => {
                    let mut asked = Asked::default();
                    for (path, (_, after)) in &landing.changes {
                        let names = names(&tied, key, path);
                        let went_on = names.iter().any(|name| handed.contains(name));
                        if !went_on
                            && (later.contains(&Later::Retired(key.clone()))
                                || later.contains(&Later::Decided(key.clone(), path.clone())))
                        {
                            continue;
                        }
                        if after.is_none() {
                            given.insert((key, path.as_str()));
                        }
                        if went_on
                            || names.into_iter().any(|name| {
                                standing.map_or_else(
                                    || {
                                        files.is_none_or(|files| files.contains_key(name))
                                            || given.contains(&(key, name))
                                    },
                                    |standing| standing.contains(&(key, name)),
                                )
                            })
                        {
                            asked.changed.insert(path.clone());
                        }
                    }
                    let judged = (!asked.changed.is_empty())
                        .then(|| reader.judge(base, new, &landing.moves, &asked))
                        .flatten();
                    if let Some(judged) = judged {
                        let marks = Rc::make_mut(&mut later);
                        for path in asked.changed {
                            let explained = judged.explained.contains(&path);
                            if !explained && judged.attributed {
                                out[at].insert(path.clone());
                            }
                            let settled = standing.is_none()
                                && files.is_some_and(|files| {
                                    let names = names(&tied, key, &path);
                                    let mut stands: BTreeSet<Option<&str>> = names
                                        .iter()
                                        .filter_map(|name| files.get(*name))
                                        .map(|bytes| Some(bytes.as_str()))
                                        .collect();
                                    if stands.is_empty() {
                                        stands.insert(None);
                                    }
                                    !names.iter().any(|name| {
                                        replaced
                                            .get(&(key, *name))
                                            .is_some_and(|befores| !befores.is_disjoint(&stands))
                                    })
                                });
                            if explained || (judged.attributed && settled) {
                                marks.insert(Later::Decided(key.clone(), path));
                            }
                        }
                    }
                    before_moves(&mut later, key, &landing.moves);
                }
            }
        }
        known[at] = later;
    }
    out
}

/// The paths each path of a module is tied to by a move, either way.
type Tied<'a> = BTreeMap<(&'a Key, &'a str), Vec<&'a str>>;

/// Every path a chain of moves ties to `path`, itself among them.
fn names<'a>(tied: &Tied<'a>, key: &'a Key, path: &'a str) -> BTreeSet<&'a str> {
    let mut out = BTreeSet::from([path]);
    let mut next = vec![path];
    while let Some(at) = next.pop() {
        for name in tied.get(&(key, at)).into_iter().flatten() {
            if out.insert(*name) {
                next.push(name);
            }
        }
    }
    out
}

/// Turn what is decided after a move into what is decided before it: an answer for
/// a file's new path is one for its old path, and whatever was decided of either
/// name is about another file than the one that held it until now.
fn before_moves(later: &mut Rc<BTreeSet<Later>>, key: &Key, moves: &Moves) {
    let mark = |path: &String| Later::Decided(key.clone(), path.clone());
    if !moves
        .iter()
        .any(|(from, to)| later.contains(&mark(from)) || later.contains(&mark(to)))
    {
        return;
    }
    let carried: Vec<Later> = moves
        .iter()
        .filter(|(_, to)| later.contains(&mark(to)))
        .map(|(from, _)| mark(from))
        .collect();
    let marks = Rc::make_mut(later);
    for (from, to) in moves {
        marks.remove(&mark(from));
        marks.remove(&mark(to));
    }
    marks.extend(carried);
}

/// The paths each step's module took up and let go of.
type Holdings = Vec<(Vec<String>, Vec<String>)>;

/// Carry every module's ledger through the history and answer what stands at the
/// head.
fn replay(
    reader: &mut Reader,
    history: &History,
    opened: &[BTreeSet<String>],
    holdings: &Holdings,
) -> Rc<Ledgers> {
    let mut after: Vec<(Rc<Ledgers>, Rc<Held>)> = Vec::with_capacity(history.steps.len());
    for (at, step) in history.steps.iter().enumerate() {
        let (mut ledgers, mut held) = joined_at(&after, &step.parents);
        if let Some(landing) = &step.landing {
            let standing = ledgers.get(&landing.key).cloned().unwrap_or_default();
            if let Some(next) = reader.after_landing(&standing, step, landing, &opened[at]) {
                Rc::make_mut(&mut ledgers).insert(landing.key.clone(), Rc::new(next));
            }
            hand_on(&mut ledgers, &landing.key, &landing.handed, &step.event);
        }
        if let (Some((key, _, _)), Some((took, let_go))) = (&step.went, holdings.get(at)) {
            if !(took.is_empty() && let_go.is_empty()) {
                let held = Rc::make_mut(&mut held);
                for path in let_go {
                    held.remove(&(path.clone(), key.clone()));
                }
                held.extend(took.iter().map(|path| (path.clone(), key.clone())));
            }
        }
        taken_over(&mut ledgers, &held, &step.event);
        after.push((ledgers, held));
    }
    let (mut ledgers, held) = joined_at(&after, &history.head);
    let last = history
        .head
        .last()
        .map(|at| history.steps[*at].event.clone());
    taken_over(&mut ledgers, &held, last.as_deref().unwrap_or_default());
    ledgers
}

/// Give what stands on the files a module handed over to the module that took
/// them.
fn hand_on(ledgers: &mut Rc<Ledgers>, giver: &Key, handed: &BTreeMap<String, Key>, event: &str) {
    for (path, taker) in handed {
        let Some(standing) = ledgers.get(giver) else {
            return;
        };
        if !(standing.open.contains_key(path) || standing.unjudged.contains(path)) {
            continue;
        }
        let mut from = (**standing).clone();
        let open = from.open.remove(path);
        let unjudged = from.unjudged.remove(path);
        if let Some(open) = &open {
            from.closed.insert(Closed {
                event: event.to_string(),
                path: path.clone(),
                seen: open.seen.clone(),
            });
        }
        let ledgers = Rc::make_mut(ledgers);
        ledgers.insert(giver.clone(), Rc::new(from));
        let to = Rc::make_mut(ledgers.entry(taker.clone()).or_default());
        if unjudged {
            to.unjudged.insert(path.clone());
        }
        if let Some(open) = open {
            stand(&mut to.open, path, open);
        }
    }
}

/// Put a finding on a path, one with the finding already standing there.
fn stand(open: &mut BTreeMap<String, Unexplained>, path: &str, mut found: Unexplained) {
    if let Some(there) = open.remove(path) {
        found.before = there.before;
        found.seen.extend(there.seen);
        found.opened = earlier(&found.opened, &there.opened);
    }
    open.insert(path.to_string(), found);
}

/// Close the findings on files a module gave up that another module holds.
fn taken_over(ledgers: &mut Rc<Ledgers>, held: &Held, event: &str) {
    if held.is_empty() {
        return;
    }
    let elsewhere = |key: &Key, path: &String| {
        held.range((path.clone(), Key::default())..)
            .take_while(|(held, _)| held == path)
            .any(|(_, holder)| holder != key)
    };
    let closing: Vec<(Key, Vec<String>)> = ledgers
        .iter()
        .filter_map(|(key, ledger)| {
            let paths: Vec<String> = ledger
                .open
                .iter()
                .filter(|(path, open)| open.now.is_none() && elsewhere(key, path))
                .map(|(path, _)| path.clone())
                .collect();
            (!paths.is_empty()).then(|| (key.clone(), paths))
        })
        .collect();
    for (key, paths) in closing {
        let Some(ledger) = Rc::make_mut(ledgers).get_mut(&key) else {
            continue;
        };
        let ledger = Rc::make_mut(ledger);
        for path in paths {
            if let Some(open) = ledger.open.remove(&path) {
                ledger.closed.insert(Closed {
                    event: event.to_string(),
                    path,
                    seen: open.seen,
                });
            }
        }
    }
}

fn joined_at(after: &[(Rc<Ledgers>, Rc<Held>)], steps: &[usize]) -> (Rc<Ledgers>, Rc<Held>) {
    let mut sides = steps.iter().map(|at| &after[*at]);
    let first = sides.next().cloned().unwrap_or_default();
    sides.fold(first, |(ledgers, held), (side, holds)| {
        let held = if Rc::ptr_eq(&held, holds) {
            held
        } else {
            Rc::new(held.union(holds).cloned().collect())
        };
        (joined_all(&ledgers, side), held)
    })
}

fn joined_all(first: &Rc<Ledgers>, second: &Rc<Ledgers>) -> Rc<Ledgers> {
    let mut out = (**first).clone();
    for (key, ledger) in second.iter() {
        let both = match out.get(key) {
            Some(prior) if !Rc::ptr_eq(prior, ledger) => Rc::new(joined(prior, ledger)),
            _ => ledger.clone(),
        };
        out.insert(key.clone(), both);
    }
    Rc::new(out)
}

/// Two lines of history merged: a finding open on either stays open unless the
/// other line alone closed it for the bytes it stands for.
fn joined(first: &Ledger, second: &Ledger) -> Ledger {
    let mut out = Ledger {
        open: BTreeMap::new(),
        closed: first.closed.union(&second.closed).cloned().collect(),
        unjudged: first.unjudged.union(&second.unjudged).cloned().collect(),
    };
    for (side, other) in [(first, second), (second, first)] {
        let elsewhere: Vec<&Closed> = other.closed.difference(&side.closed).collect();
        for (path, open) in &side.open {
            let closed = elsewhere
                .iter()
                .any(|closed| &closed.path == path && closed.seen.contains(&open.now));
            if closed {
                continue;
            }
            match out.open.get_mut(path) {
                Some(kept) => {
                    let mut seen = kept.seen.clone();
                    seen.extend(open.seen.iter().cloned());
                    let opened = earlier(&kept.opened, &open.opened);
                    if open.seen.len() > kept.seen.len() && open.seen.is_superset(&kept.seen) {
                        *kept = open.clone();
                    }
                    kept.seen = seen;
                    kept.opened = opened;
                }
                None => {
                    out.open.insert(path.clone(), open.clone());
                }
            }
        }
    }
    out
}

/// The opening of two findings that became one, or none where either is unknown.
fn earlier(one: &Option<Opener>, other: &Option<Opener>) -> Option<Opener> {
    one.as_ref()
        .zip(other.as_ref())
        .map(|(one, other)| one.min(other).clone())
}

/// The store as the history passes read it, each object read once.
struct Reader<'a> {
    store: &'a Store,
    states: BTreeMap<String, Option<Rc<ModuleState>>>,
    trees: BTreeMap<String, Tree>,
    bodies: BTreeMap<String, Option<Rc<str>>>,
    records: BTreeMap<String, Option<Rc<Vec<Entry>>>>,
    indexes: BTreeMap<String, Rc<BlockIndex>>,
    blocks: BTreeMap<(String, String), Rc<Vec<ChangedBlock>>>,
}

/// The attribution one state records, with the body it was proven against.
struct Side {
    record: String,
    prompt: String,
    body: Rc<str>,
    entries: Rc<Vec<Entry>>,
}

/// A claim as a landing is compared with the one before it: the words of its
/// prompt range rather than its line numbers, which move under an edit elsewhere,
/// with the file, the code range and the note. A law has no file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Claim {
    file: Option<String>,
    prompt: Option<String>,
    code: Option<(u32, u32)>,
    note: String,
}

/// The files of one landing to be judged: the ones it changed, the ones it left
/// alone and the given-up ones a note may name.
#[derive(Default)]
struct Asked {
    changed: BTreeSet<String>,
    untouched: BTreeSet<String>,
    given_up: BTreeSet<String>,
}

/// What one landing says about some files of its module.
#[derive(Default)]
struct Judgement {
    /// Both states record an attribution, so ownership can be told at all.
    attributed: bool,
    explained: BTreeSet<String>,
    claimed: BTreeSet<String>,
    named: BTreeSet<String>,
}

impl<'a> Reader<'a> {
    fn over(store: &'a Store) -> Self {
        Reader {
            store,
            states: BTreeMap::new(),
            trees: BTreeMap::new(),
            bodies: BTreeMap::new(),
            records: BTreeMap::new(),
            indexes: BTreeMap::new(),
            blocks: BTreeMap::new(),
        }
    }

    fn state(&mut self, name: &str) -> Option<Rc<ModuleState>> {
        let store = self.store;
        self.states
            .entry(name.to_string())
            .or_insert_with(|| read_module_state(store, name).ok().map(Rc::new))
            .clone()
    }

    /// Which files each hand-over moved between which modules, from the trees of
    /// the giving module.
    fn hand_overs(&mut self, transitions: &[Listed]) -> HandOvers {
        let mut out = HandOvers::default();
        for (_, name, transition) in transitions {
            if transition["kind"] != "handed-over" {
                continue;
            }
            let taking = transition["readSet"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find_map(|read| read.strip_prefix("handed-over-to:"));
            let Some((_, taking, taker)) =
                taking.and_then(|taking| transitions.iter().find(|(_, name, _)| name == taking))
            else {
                continue;
            };
            let member = |name: &str| transition[name].as_str().unwrap_or_default();
            let (base, new) = (
                self.state(member("baseStateKey")),
                self.state(member("newState")),
            );
            let Some(changes) = base
                .zip(new)
                .and_then(|(base, new)| self.changes(&base.output_tree, &new.output_tree))
            else {
                continue;
            };
            for (path, change) in changes {
                if let (Some(bytes), None) = change {
                    out.gave
                        .entry(name.clone())
                        .or_default()
                        .insert(path.clone(), key_of(taker));
                    out.took
                        .entry(taking.clone())
                        .or_default()
                        .insert(path, bytes);
                }
            }
            out.givers.insert(key_of(transition));
        }
        out
    }

    /// One transition of a module as drift reads it. A file it gave away is no
    /// change of its. One it took is none either with the bytes it came with, and
    /// otherwise a change from those bytes. A first landing adopts what it holds,
    /// except what changed hands.
    fn landing(
        &mut self,
        key: Key,
        base: &str,
        new: &str,
        name: &str,
        hands: &HandOvers,
    ) -> Option<Landing> {
        if new.is_empty() {
            return Some(Landing {
                key,
                states: None,
                changes: BTreeMap::new(),
                moves: Moves::new(),
                arrived: BTreeMap::new(),
                handed: BTreeMap::new(),
            });
        }
        let new = self.state(new)?;
        let took = hands.took.get(name);
        let (base, mut changes) = match self.state(base) {
            Some(base) => {
                let changes = self.changes(&base.output_tree, &new.output_tree)?;
                (base, changes)
            }
            None => {
                let took = took?;
                let changes = self
                    .files(&new.output_tree)?
                    .into_iter()
                    .filter(|(path, _)| took.contains_key(path))
                    .map(|(path, bytes)| (path, (None, Some(bytes))))
                    .collect();
                let empty = empty_module_state(&key.1, &key.0, &empty_tree_hash());
                (Rc::new(empty), changes)
            }
        };
        let handed = hands.gave.get(name).cloned().unwrap_or_default();
        changes.retain(|path, _| !handed.contains_key(path));
        let mut brought = BTreeMap::new();
        for (path, bytes) in took.into_iter().flatten() {
            let after = changes.get(path).and_then(|(_, after)| after.clone());
            if after.as_ref() == Some(bytes) {
                changes.remove(path);
                brought.insert(path.clone(), bytes.clone());
            } else if let Some(change) = changes.get_mut(path) {
                change.0 = Some(bytes.clone());
            }
        }
        let (moves, mut arrived) = take_moves(&mut changes);
        arrived.extend(brought);
        Some(Landing {
            key,
            states: Some((base, new)),
            changes,
            moves,
            arrived,
            handed,
        })
    }

    fn load(&mut self, root: &str) -> Option<()> {
        load_tree_objects(self.store, root, &mut self.trees).ok()
    }

    fn changes(&mut self, old: &str, new: &str) -> Option<BTreeMap<String, Moved>> {
        if old == new {
            return Some(BTreeMap::new());
        }
        self.load(old)?;
        self.load(new)?;
        let changes = diff_trees(Some(old), Some(new), &self.trees).ok()?;
        Some(
            changes
                .into_iter()
                .map(|change| match change {
                    TreeChange::Added { path, hash, .. } => (path, (None, Some(hash))),
                    TreeChange::Removed { path, hash, .. } => (path, (Some(hash), None)),
                    TreeChange::Modified {
                        path,
                        old_hash,
                        new_hash,
                        ..
                    } => (path, (Some(old_hash), Some(new_hash))),
                })
                .collect(),
        )
    }

    /// The files of a module tree by path, `None` where it cannot be read.
    fn files(&mut self, root: &str) -> Option<BTreeMap<String, String>> {
        self.load(root)?;
        let held = diff_trees(None, Some(root), &self.trees).ok()?;
        Some(
            held.into_iter()
                .filter_map(|change| match change {
                    TreeChange::Added { path, hash, .. } => Some((path, hash)),
                    _ => None,
                })
                .collect(),
        )
    }

    /// The files each module holds at the head, `None` where its tree cannot be
    /// read.
    fn head_files(
        &mut self,
        states: &BTreeMap<Key, String>,
    ) -> BTreeMap<Key, Option<BTreeMap<String, String>>> {
        let mut out = BTreeMap::new();
        for (key, name) in states {
            let files = self
                .state(name)
                .and_then(|state| self.files(&state.output_tree));
            out.insert(key.clone(), files);
        }
        out
    }

    /// Which of the paths a finding can be given up on each module took up and
    /// let go of, by every transition of every module.
    fn holdings(&mut self, history: &History, opened: &[BTreeSet<String>]) -> Holdings {
        let mut possible: BTreeSet<&str> = opened.iter().flatten().map(String::as_str).collect();
        let landings = || {
            history
                .steps
                .iter()
                .filter_map(|step| step.landing.as_ref())
        };
        possible.extend(landings().flat_map(|landing| landing.arrived.keys().map(String::as_str)));
        let gone: BTreeSet<&str> = landings()
            .flat_map(|landing| &landing.changes)
            .filter(|(path, (_, after))| after.is_none() && possible.contains(path.as_str()))
            .map(|(path, _)| path.as_str())
            .collect();
        if gone.is_empty() {
            return Vec::new();
        }
        let mut known: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (key, base, new) in history.steps.iter().filter_map(|step| step.went.as_ref()) {
            for name in [base, new] {
                if !name.is_empty() && !known.contains_key(name.as_str()) {
                    let mut held = self.paths_of(key, name);
                    held.retain(|path| gone.contains(path.as_str()));
                    known.insert(name, held);
                }
            }
        }
        let none = BTreeSet::new();
        history
            .steps
            .iter()
            .map(|step| {
                let Some((_, base, new)) = &step.went else {
                    return (Vec::new(), Vec::new());
                };
                let was = known.get(base.as_str()).unwrap_or(&none);
                let is = known.get(new.as_str()).unwrap_or(&none);
                (
                    is.difference(was).cloned().collect(),
                    was.difference(is).cloned().collect(),
                )
            })
            .collect()
    }

    /// The files one state holds: a generated module's output tree, or what an
    /// anchored module covers.
    fn paths_of(&mut self, key: &Key, name: &str) -> BTreeSet<String> {
        if key.0 == ModuleKind::Anchored.as_str() {
            return get_json(self.store, name, ObjectKind::ModuleState)
                .ok()
                .and_then(|body| Some(body["coverage"].as_object()?.keys().cloned().collect()))
                .unwrap_or_default();
        }
        self.state(name)
            .and_then(|state| self.files(&state.output_tree))
            .map(|files| files.into_keys().collect())
            .unwrap_or_default()
    }

    /// The attribution of a state: `Some(None)` where it records none, `None`
    /// where an object it names cannot be read.
    fn side(&mut self, state: &ModuleState) -> Option<Option<Side>> {
        let Some(recorded) = &state.attribution else {
            return Some(None);
        };
        let store = self.store;
        let text = |name: &str| {
            get_blob(store, name)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        let body = self
            .bodies
            .entry(recorded.prompt_hash.clone())
            .or_insert_with(|| text(&recorded.prompt_hash).map(Rc::from))
            .clone()?;
        let entries = self
            .records
            .entry(recorded.record.clone())
            .or_insert_with(|| {
                attribution::parse(&text(&recorded.record)?).map(|record| Rc::new(record.entries))
            })
            .clone()?;
        Some(Some(Side {
            record: recorded.record.clone(),
            prompt: recorded.prompt_hash.clone(),
            body,
            entries,
        }))
    }

    /// Whether the store holds what a state's attribution names.
    fn present(&self, state: &ModuleState) -> bool {
        let Some(recorded) = &state.attribution else {
            return true;
        };
        [&recorded.record, &recorded.prompt_hash]
            .into_iter()
            .all(|name| self.store.lists(name) == Some(true))
    }

    fn changed_blocks(&mut self, old: &Side, new: &Side) -> Rc<Vec<ChangedBlock>> {
        let key = (old.prompt.clone(), new.prompt.clone());
        if let Some(known) = self.blocks.get(&key) {
            return known.clone();
        }
        let (old_index, new_index) = (self.index(old), self.index(new));
        let blocks: Rc<Vec<ChangedBlock>> = Rc::new(
            diff_prompt(&old_index, &old.body, &new_index, &new.body)
                .into_iter()
                .filter(|block| {
                    [&block.old, &block.new]
                        .into_iter()
                        .flatten()
                        .any(|occurrence| !occurrence.text.trim().is_empty())
                })
                .collect(),
        );
        self.blocks.insert(key, blocks.clone());
        blocks
    }

    fn index(&mut self, side: &Side) -> Rc<BlockIndex> {
        self.indexes
            .entry(side.prompt.clone())
            .or_insert_with(|| Rc::new(blank_blind_index(&side.body)))
            .clone()
    }

    /// One landing applied to a module's ledger, or `None` where it moves
    /// nothing: nothing to open or close, or a store that cannot say what it did.
    fn after_landing(
        &mut self,
        standing: &Ledger,
        step: &Step,
        landing: &Landing,
        opened: &BTreeSet<String>,
    ) -> Option<Ledger> {
        let Some((base, new)) = &landing.states else {
            let held = !(standing.open.is_empty() && standing.unjudged.is_empty());
            return held.then(|| retired(standing, &step.event));
        };
        let followed = followed(standing, &step.event, &landing.moves);
        let standing = followed.as_ref().unwrap_or(standing);
        if !(self.present(base) && self.present(new)) {
            return Some(unjudged(standing, landing));
        }
        if standing.open.is_empty() && standing.unjudged.is_empty() && opened.is_empty() {
            return None;
        }
        let mut asked = Asked::default();
        for (path, open) in &standing.open {
            let held_again = open.now.is_none() && landing.arrived.contains_key(path);
            if landing.changes.contains_key(path) || held_again {
                asked.changed.insert(path.clone());
            } else if open.now.is_some() {
                asked.untouched.insert(path.clone());
            } else {
                asked.given_up.insert(path.clone());
            }
        }
        for (path, (_, after)) in &landing.changes {
            if standing.unjudged.contains(path) {
                asked.changed.insert(path.clone());
            }
            if after.is_none() && (opened.contains(path) || standing.open.contains_key(path)) {
                asked.given_up.insert(path.clone());
            }
        }
        let judged = if asked.changed.is_empty()
            && asked.untouched.is_empty()
            && asked.given_up.is_empty()
        {
            Judgement::default()
        } else {
            match self.judge(base, new, &landing.moves, &asked) {
                Some(judged) => judged,
                None => return Some(unjudged(standing, landing)),
            }
        };
        Some(landed(standing, step, landing, &judged, opened))
    }

    /// Which of these files a changed prompt block owns, by the store's own
    /// differ over the claims both states record, which untouched ones the new
    /// record holds a claim on that the one before it did not, and which given-up
    /// ones the note of a new claim names. The map `add` writes by itself owns
    /// only what the landing changed. The old record is read under the names the
    /// landing's moves gave its files.
    fn judge(
        &mut self,
        base: &ModuleState,
        new: &ModuleState,
        moves: &Moves,
        asked: &Asked,
    ) -> Option<Judgement> {
        if !(self.present(base) && self.present(new)) {
            return None;
        }
        let recorded = base.attribution.as_ref().zip(new.attribution.as_ref());
        let mut out = Judgement {
            attributed: recorded.is_some(),
            ..Judgement::default()
        };
        let body_stands = recorded.is_some_and(|(old, new)| old.prompt_hash == new.prompt_hash);
        let claims_stand = recorded.is_some_and(|(old, new)| old.record == new.record);
        if body_stands
            && (claims_stand || (asked.untouched.is_empty() && asked.given_up.is_empty()))
        {
            return Some(out);
        }
        let old = self.side(base)?.map(|side| renamed(side, moves));
        let now = self.side(new)?;
        if let (Some(old), Some(now)) = (&old, &now) {
            if old.prompt != now.prompt {
                for (root, wanted, any_map) in [
                    (Some(base.output_tree.as_str()), &asked.changed, true),
                    (None, &asked.untouched, false),
                ] {
                    let among = |side: &Side| {
                        ownership(side, &new.module, &new.target, |entry, file| {
                            wanted.contains(file) && (any_map || !attribution::is_automatic(entry))
                        })
                    };
                    let (owned_before, owned_after) = (among(old), among(now));
                    if owned_before.entries.is_empty() && owned_after.entries.is_empty() {
                        continue;
                    }
                    let (old_index, new_index) = (self.index(old), self.index(now));
                    let blocks = self.changed_blocks(old, now);
                    if blocks.is_empty() {
                        break;
                    }
                    self.load(&new.output_tree)?;
                    if let Some(root) = root {
                        self.load(root)?;
                    }
                    let bundle = build_bundle(
                        &new.module,
                        &blocks,
                        &old_index,
                        &owned_before,
                        &new_index,
                        &owned_after,
                        root,
                        Some(&new.output_tree),
                        &self.trees,
                    )
                    .ok()?;
                    out.explained
                        .extend(owned_files(&bundle).filter(|file| wanted.contains(file)));
                }
            }
        }
        if let Some(now) = &now {
            let same = old
                .as_ref()
                .is_some_and(|old| old.record == now.record && old.prompt == now.prompt);
            if !same {
                for path in &asked.untouched {
                    let on = |entry: &Entry| entry.file.as_deref() == Some(path);
                    let held = old.as_ref().map(|old| claims(old, on)).unwrap_or_default();
                    if !claims(now, on).is_subset(&held) {
                        out.claimed.insert(path.clone());
                    }
                }
                let naming = |entry: &Entry| {
                    asked
                        .given_up
                        .iter()
                        .any(|path| entry.note.contains(path.as_str()))
                };
                let named = claims(now, naming);
                if !named.is_empty() {
                    let held = old
                        .as_ref()
                        .map(|old| claims(old, naming))
                        .unwrap_or_default();
                    for claim in named.difference(&held) {
                        out.named.extend(
                            asked
                                .given_up
                                .iter()
                                .filter(|path| claim.note.contains(path.as_str()))
                                .cloned(),
                        );
                    }
                }
            }
        }
        Some(out)
    }
}

/// The ownership one side records over the wanted files, as the store's differ
/// reads it.
fn ownership(
    side: &Side,
    module: &str,
    target: &str,
    wanted: impl Fn(&Entry, &String) -> bool,
) -> store_diff::Attribution {
    let last = side.body.lines().count().max(1) as u32;
    let entries = side
        .entries
        .iter()
        .filter_map(|entry| {
            let file = entry.file.as_ref().filter(|file| wanted(entry, file))?;
            Some(OwnershipEntry {
                prompt_lines: if entry.whole_prompt {
                    [1, last]
                } else {
                    [entry.prompt_start, entry.prompt_end]
                },
                file: file.clone(),
                lines: [entry.line_start, entry.line_end],
                note: entry.note.clone(),
            })
        })
        .collect();
    store_diff::Attribution {
        module: module.to_string(),
        target: target.to_string(),
        entries,
    }
}

/// The wanted claims one side records, less the automatic map, which nobody made.
fn claims(side: &Side, wanted: impl Fn(&Entry) -> bool) -> BTreeSet<Claim> {
    let lines: Vec<&str> = side.body.lines().collect();
    side.entries
        .iter()
        .filter(|entry| wanted(entry) && !attribution::is_automatic(entry))
        .map(|entry| {
            let words = lines
                .iter()
                .take(entry.prompt_end as usize)
                .skip((entry.prompt_start as usize).saturating_sub(1))
                .flat_map(|line| line.split_whitespace())
                .collect::<Vec<_>>()
                .join(" ");
            Claim {
                file: entry.file.clone(),
                prompt: (!entry.whole_prompt).then_some(words),
                code: (!entry.whole_file && entry.file.is_some())
                    .then_some((entry.line_start, entry.line_end)),
                note: entry.note.clone(),
            }
        })
        .collect()
}

fn owned_files(bundle: &Bundle) -> impl Iterator<Item = String> + '_ {
    bundle
        .owned_old
        .iter()
        .chain(&bundle.owned_new)
        .map(|record| record.file.clone())
}

/// Take out of a landing's changes the files it only moved: a path removed and a
/// path added with the same bytes, paired in path order. The second answer is the
/// bytes each new path got.
fn take_moves(changes: &mut BTreeMap<String, Moved>) -> (Moves, BTreeMap<String, String>) {
    let mut arriving: BTreeMap<&str, VecDeque<&str>> = BTreeMap::new();
    for (path, change) in changes.iter() {
        if let (None, Some(bytes)) = change {
            arriving.entry(bytes).or_default().push_back(path);
        }
    }
    let mut arrived = BTreeMap::new();
    let moves: Moves = changes
        .iter()
        .filter_map(|(path, change)| match change {
            (Some(bytes), None) => {
                let to = arriving.get_mut(bytes.as_str())?.pop_front()?.to_string();
                arrived.insert(to.clone(), bytes.clone());
                Some((path.clone(), to))
            }
            _ => None,
        })
        .collect();
    for (from, to) in &moves {
        changes.remove(from);
        changes.remove(to);
    }
    (moves, arrived)
}

/// A side with its claims under the names a landing's moves gave their files.
fn renamed(mut side: Side, moves: &Moves) -> Side {
    if moves.is_empty() {
        return side;
    }
    let mut entries = (*side.entries).clone();
    for entry in &mut entries {
        if let Some(to) = entry.file.as_ref().and_then(|file| moves.get(file)) {
            entry.file = Some(to.clone());
        }
    }
    side.entries = Rc::new(entries);
    side
}

/// The block index of a body with each block named by its text less the blank
/// lines before and after it, so the store's differ calls two blocks the same
/// when those lines are all that tells them apart.
fn blank_blind_index(body: &str) -> BlockIndex {
    let mut index = segment(body, SEG_VERSION);
    let name = |start: u32, end: u32| {
        let lines: Vec<&str> = body[start as usize..end as usize].lines().collect();
        let said = |line: &&str| !line.trim().is_empty();
        match (lines.iter().position(said), lines.iter().rposition(said)) {
            (Some(first), Some(last)) => hex_sha256(lines[first..=last].join("\n").as_bytes()),
            _ => hex_sha256(b""),
        }
    };
    for atom in &mut index.atoms {
        atom.content_hash = name(atom.byte_start, atom.byte_end);
    }
    for sentence in &mut index.sub_spans {
        sentence.content_hash = name(sentence.byte_start, sentence.byte_end);
    }
    index
}

/// The ledger once a landing's moves are made, or `None` where they move nothing
/// open. A finding goes on at its file's new path and is closed at the old one,
/// so a merge with a side that did not move the file keeps it once. One already
/// standing at the new path, over a file given up there, becomes the same one.
fn followed(standing: &Ledger, event: &str, moves: &Moves) -> Option<Ledger> {
    if !moves
        .keys()
        .any(|from| standing.open.contains_key(from) || standing.unjudged.contains(from))
    {
        return None;
    }
    let mut next = standing.clone();
    for (from, to) in moves {
        if next.unjudged.remove(from) {
            next.unjudged.insert(to.clone());
        }
        let Some(open) = next.open.remove(from) else {
            continue;
        };
        next.closed.insert(Closed {
            event: event.to_string(),
            path: from.clone(),
            seen: open.seen.clone(),
        });
        stand(&mut next.open, to, open);
    }
    Some(next)
}

/// The ledger after a landing that cannot be judged: what stood still stands,
/// and a later finding on a file it changed cannot say where it came from.
fn unjudged(standing: &Ledger, landing: &Landing) -> Ledger {
    let mut next = standing.clone();
    next.unjudged.extend(landing.changes.keys().cloned());
    next
}

/// A module's end closes everything it held.
fn retired(standing: &Ledger, event: &str) -> Ledger {
    let mut closed = standing.closed.clone();
    closed.extend(standing.open.iter().map(|(path, open)| Closed {
        event: event.to_string(),
        path: path.clone(),
        seen: open.seen.clone(),
    }));
    Ledger {
        closed,
        ..Ledger::default()
    }
}

/// Close what the landing explains, takes back, claims anew or names as given up,
/// keep the rest open, and open what it changed and did not explain.
fn landed(
    standing: &Ledger,
    step: &Step,
    landing: &Landing,
    judged: &Judgement,
    opened: &BTreeSet<String>,
) -> Ledger {
    let mut next = standing.clone();
    next.unjudged
        .retain(|path| !judged.explained.contains(path));
    for (path, open) in &standing.open {
        let after = landing.changes.get(path).map(|(_, after)| after.clone());
        let now = after
            .or_else(|| landing.arrived.get(path).cloned().map(Some))
            .unwrap_or_else(|| open.now.clone());
        let mut seen = open.seen.clone();
        seen.insert(now.clone());
        let closes = judged.explained.contains(path)
            || judged.claimed.contains(path)
            || (now.is_none() && judged.named.contains(path))
            || now == open.before;
        if closes {
            next.open.remove(path);
            next.unjudged.remove(path);
            next.closed.insert(Closed {
                event: step.event.clone(),
                path: path.clone(),
                seen,
            });
        } else {
            next.open.insert(
                path.clone(),
                Unexplained {
                    now,
                    seen,
                    ..open.clone()
                },
            );
        }
    }
    for path in opened {
        if standing.open.contains_key(path) {
            continue;
        }
        if let Some((before, now)) = landing.changes.get(path) {
            if now.is_none() && judged.named.contains(path) {
                continue;
            }
            let dated = !standing.unjudged.contains(path);
            next.open.insert(
                path.clone(),
                Unexplained {
                    before: before.clone(),
                    now: now.clone(),
                    seen: BTreeSet::from([now.clone()]),
                    opened: dated.then(|| step.at.clone()),
                },
            );
        }
    }
    next
}

/// One hunk of a diff: how many lines it removes, and the first line and count of
/// its new side.
#[derive(Debug, Clone, Copy)]
struct Hunk {
    removed: u32,
    new: (u32, u32),
}

impl Hunk {
    /// The part of a run of lines the hunk added or changed.
    fn cut(self, (first, last): (u32, u32)) -> Option<(u32, u32)> {
        let (start, count) = self.new;
        let part = (first.max(start), last.min((start + count).checked_sub(1)?));
        (count > 0 && part.0 <= part.1).then_some(part)
    }

    /// Whether the hunk removes lines in the gap after `line`. Git numbers a gap
    /// above the first line 0, and a finding numbers it 1.
    fn removes_after(self, line: u32) -> bool {
        let (start, count) = self.new;
        match count {
            0 => self.removed > 0 && start.max(1) == line,
            _ => self.removed > 0 && start <= line + 1 && line < start + count,
        }
    }
}

/// The hunks of a unified diff, by workspace-relative path.
type Hunks = BTreeMap<String, Vec<Hunk>>;

/// Where the workspace sits inside its git repository, as a path prefix ending in
/// a slash, because a diff names paths from the repository's root.
pub(crate) fn repository_prefix(workspace: &Path) -> String {
    crate::git::enclosing_repository(workspace)
        .and_then(|root| workspace.strip_prefix(root).ok().map(Path::to_path_buf))
        .map(|inner| inner.to_string_lossy().replace('\\', "/"))
        .filter(|inner| !inner.is_empty())
        .map_or_else(String::new, |inner| format!("{inner}/"))
}

/// Read a `git diff --unified=0`. A hunk that only deletes adds no line on the
/// new side, and the hunks of a file it deletes, which has no new side, are kept
/// under the old name. A file it renames away counts as removed whole.
///
/// Every body line is counted against its hunk header, so an added line that
/// reads like a file header is never taken for one.
fn parse_hunks(diff: &str, prefix: &str) -> Hunks {
    let mut out: Hunks = BTreeMap::new();
    let mut file: Option<String> = None;
    let mut old_name: Option<String> = None;
    let mut body = (0u32, 0u32);
    let inside = |named: Option<String>| {
        named.and_then(|path| path.strip_prefix(prefix).map(str::to_string))
    };
    for line in diff.lines() {
        if body.0 > 0 && line.starts_with('-') {
            body.0 -= 1;
            continue;
        }
        if body.1 > 0 && line.starts_with('+') {
            body.1 -= 1;
            continue;
        }
        if let Some(named) = line.strip_prefix("--- ") {
            old_name = inside(diffed_path(named, "a/"));
            continue;
        }
        if let Some(named) = line.strip_prefix("rename from ") {
            if let Some(path) = inside(diffed_path(named, "")) {
                out.entry(path).or_default().push(Hunk {
                    removed: u32::MAX,
                    new: (0, 0),
                });
            }
            continue;
        }
        if let Some(named) = line.strip_prefix("rename to ") {
            if let Some(path) = inside(diffed_path(named, "")) {
                out.entry(path).or_default();
            }
            continue;
        }
        if let Some(named) = line.strip_prefix("+++ ") {
            file = inside(diffed_path(named, "b/")).or_else(|| old_name.take());
            if let Some(path) = &file {
                out.entry(path.clone()).or_default();
            }
            continue;
        }
        let Some((old, new)) = line.strip_prefix("@@ ").and_then(hunk_ranges) else {
            continue;
        };
        body = (old.1, new.1);
        if let Some(path) = &file {
            out.entry(path.clone()).or_default().push(Hunk {
                removed: old.1,
                new,
            });
        }
    }
    out
}

/// The start and count of both sides of a hunk header.
fn hunk_ranges(header: &str) -> Option<((u32, u32), (u32, u32))> {
    let mut words = header.split(' ');
    let mut side = |sign: char| {
        let range = words.next()?.strip_prefix(sign)?;
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        Some((start.parse().ok()?, count.parse().ok()?))
    };
    Some((side('-')?, side('+')?))
}

/// The path a `---`, `+++` or `rename from` line names, without git's `side`
/// prefix, unquoted when git quoted it, or `None` for `/dev/null`.
fn diffed_path(named: &str, side: &str) -> Option<String> {
    let named = named.split('\t').next().unwrap_or(named);
    let path = match named
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(quoted) => unquote(quoted)?,
        None => named.to_string(),
    };
    (path != "/dev/null").then(|| path.strip_prefix(side).unwrap_or(&path).to_string())
}

/// Undo git's C-style path quoting.
pub(crate) fn unquote(quoted: &str) -> Option<String> {
    let mut out: Vec<u8> = Vec::new();
    let mut bytes = quoted.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        out.push(match bytes.next()? {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            first @ b'0'..=b'3' => {
                let digit =
                    |byte: Option<u8>| byte.filter(u8::is_ascii_digit).map(|byte| byte - b'0');
                (first - b'0') * 64 + digit(bytes.next())? * 8 + digit(bytes.next())?
            }
            other => other,
        });
    }
    String::from_utf8(out).ok()
}

/// One finding as a diff's hunks cut it: an uncovered change keeps the lines the
/// diff touched and disappears when it touched none, a removal stays when a hunk
/// removes lines at the same place, and every other finding is
/// untouched, because only an uncovered change is about the diff.
fn within_hunks(finding: Value, hunks: &Hunks) -> Vec<Value> {
    if finding["type"].as_str() != Some(Kind::UncoveredChange.wire().1) {
        return vec![finding];
    }
    let Some(touched) = finding["path"].as_str().and_then(|path| hunks.get(path)) else {
        return Vec::new();
    };
    let line = |at: usize| finding["lines"][at].as_u64().map(|line| line as u32);
    let (Some(first), Some(last)) = (line(0), line(1)) else {
        return vec![finding];
    };
    if finding.get("deleted").is_some() {
        let kept = touched.iter().any(|hunk| hunk.removes_after(first));
        return kept.then_some(finding).into_iter().collect();
    }
    touched
        .iter()
        .filter_map(|hunk| hunk.cut((first, last)))
        .map(|lines| {
            let mut cut = finding.clone();
            cut["lines"] = json!(lines);
            identified(cut)
        })
        .collect()
}
