//! Deterministic drift: what moved between the committed record and the working
//! tree, without judging whether a sentence is still true.
//!
//! Level d0 is bytes: a file is not the one the module's last landing saw. Level
//! d1 is references: a claim whose lines no fingerprint carried, a sentence no
//! code answers to, changed code no sentence claims, and a satisfied spec section
//! whose text moved. Everything here is derived at read time and nothing is
//! stored, so a finding appears and heals without a transition. A finding never
//! says which side is wrong: that is a person's call.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use napl_store::hash::content_hash;
use napl_store::store_blocks::{segment, SEG_VERSION};
use napl_store::store_diff::{self, build_bundle, diff_prompt, OwnershipEntry};
use napl_store::store_hash::ObjectKind;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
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
use crate::objects::{event_transition, read_module_state, ModuleState};
use crate::porcelain::causal_order;
use crate::reanchor::{file_hash_hex, follow, Tracked};
use crate::source::SourceModule;
use crate::store_view::{
    flatten_tree, get_blob, get_json, has_object, load_tree_objects, ObjectSource,
};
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
        identified(Value::Object(out))
    }
}

/// Name a finding after its own content, so the same finding keeps its id across
/// runs and machines.
fn identified(mut finding: Value) -> Value {
    if let Some(members) = finding.as_object_mut() {
        members.remove("id");
    }
    let id = content_hash(&String::from_utf8_lossy(&canonical_bytes(&finding)))[..16].to_string();
    finding["id"] = json!(id);
    finding
}

/// The drift report of a workspace: `{head, findings}`, findings in module order.
pub fn report(workspace: &Path) -> Result<Value> {
    let store = disk::open(workspace);
    let Some(head) = store.head()? else {
        return Ok(json!({"findings": [], "head": Value::Null}));
    };
    let states = head_states(&store, Some(&head))?;
    let sources = discover_sources(workspace)?;
    let mut findings: BTreeSet<Finding> = BTreeSet::new();
    let history = generated_history(&store, &head, &sources)?;
    for source in &sources {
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
    if !has_object(store, &state.output_tree) {
        return Ok(());
    }
    let mut push = |kind: Kind, path: &str, lines: Option<(u32, u32)>, sentence: Option<String>| {
        findings.insert(finding_at(source, kind, path, lines, sentence));
    };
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
    for path in unowned_changes(store, state, landed)? {
        push(Kind::UncoveredChange, &path, None, None);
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

/// What the last transition of one generated module landed on.
#[derive(Debug, Clone, Default)]
struct Landed {
    base_state: String,
    /// Each satisfied section's hash in the spec prompts committed by then.
    satisfied: BTreeMap<String, Option<String>>,
}

/// The last transition of every generated module, read in one walk of the
/// history. A generated state records no section hash, so what a module last
/// landed against is the spec prompt history had reached at that transition.
fn generated_history(
    store: &Store,
    head: &str,
    sources: &[SourceModule],
) -> Result<BTreeMap<(String, String), Landed>> {
    let mut out: BTreeMap<(String, String), Landed> = BTreeMap::new();
    let generated: BTreeMap<&str, &SourceModule> = sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Generated)
        .map(|source| (source.module.as_str(), source))
        .collect();
    if generated.is_empty() {
        return Ok(out);
    }
    let mut specs: BTreeMap<String, String> = BTreeMap::new();
    for event in causal_order(store, head)? {
        let transition = get_json(
            store,
            &event_transition(store, &event)?,
            ObjectKind::Transition,
        )?;
        let module = transition["module"].as_str().unwrap_or_default();
        let target = transition["target"].as_str().unwrap_or_default();
        if target == ModuleKind::Spec.as_str() {
            match transition["prompt"].as_str() {
                Some(prompt) => specs.insert(module.to_string(), prompt.to_string()),
                None => specs.remove(module),
            };
            continue;
        }
        let Some(source) = generated.get(module) else {
            continue;
        };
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
        out.insert(
            (target.to_string(), module.to_string()),
            Landed {
                base_state: transition["baseStateKey"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                satisfied,
            },
        );
    }
    Ok(out)
}

/// The files a generated module's last transition changed that no changed prompt
/// block owns, read off the two stored trees by the store's own differ.
fn unowned_changes(
    store: &Store,
    state: &ModuleState,
    landed: Option<&Landed>,
) -> Result<Vec<String>> {
    let Some(base) = landed
        .map(|landed| landed.base_state.as_str())
        .filter(|base| has_object(store, base))
    else {
        return Ok(Vec::new());
    };
    let base = read_module_state(store, base)?;
    if base.output_tree == state.output_tree || !has_object(store, &base.output_tree) {
        return Ok(Vec::new());
    }
    let (Some(old), Some(new)) = (owned_side(store, &base)?, owned_side(store, state)?) else {
        return Ok(Vec::new());
    };
    let old_index = segment(&old.0, SEG_VERSION);
    let new_index = segment(&new.0, SEG_VERSION);
    let changes = diff_prompt(&old_index, &old.0, &new_index, &new.0);
    let mut trees = BTreeMap::new();
    load_tree_objects(store, &base.output_tree, &mut trees)?;
    load_tree_objects(store, &state.output_tree, &mut trees)?;
    let bundle = build_bundle(
        &state.module,
        &changes,
        &old_index,
        &old.1,
        &new_index,
        &new.1,
        Some(&base.output_tree),
        Some(&state.output_tree),
        &trees,
    );
    Ok(bundle
        .map(|bundle| {
            bundle
                .unowned
                .into_iter()
                .map(|change| change.path)
                .collect()
        })
        .unwrap_or_default())
}

/// One side of a transition as the store's differ reads it: the semantic body and
/// the ownership recorded over it.
fn owned_side(
    store: &Store,
    state: &ModuleState,
) -> Result<Option<(String, store_diff::Attribution)>> {
    let Some(recorded) = &state.attribution else {
        return Ok(None);
    };
    if !has_object(store, &recorded.prompt_hash) {
        return Ok(None);
    }
    let body = String::from_utf8_lossy(&get_blob(store, &recorded.prompt_hash)?).into_owned();
    let last = body.lines().count().max(1) as u32;
    let entries = attribution_entries(store, state)?
        .into_iter()
        .filter_map(|entry| {
            Some(OwnershipEntry {
                prompt_lines: if entry.whole_prompt {
                    [1, last]
                } else {
                    [entry.prompt_start, entry.prompt_end]
                },
                file: entry.file?,
                lines: [entry.line_start, entry.line_end],
                note: entry.note,
            })
        })
        .collect();
    Ok(Some((
        body,
        store_diff::Attribution {
            module: state.module.clone(),
            target: state.target.clone(),
            entries,
        },
    )))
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
