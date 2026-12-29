//! Module kinds: `generated`, `anchored` and `spec`.
//!
//! A generated module owns the code its prompt describes. An anchored module
//! describes code somebody else owns, in any language: it records which lines of
//! its covered files each sentence claims, and one line map per covered file, and
//! it never records the code's bytes. A spec module describes no code at all, and
//! other modules name the sections of it they satisfy.
//!
//! An anchored or spec state sits in the snapshot beside the generated ones under
//! the kind's own name in the target position, so every reader that asks about a
//! target keeps its answer. This module owns that state's payload, the landing
//! that moves it, and the observation of it against the working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use napl_store::store_hash::{object_name, ObjectKind};
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_linemap::object;
use napl_store::store_txn_core::{CommitMarker, InstallStep};
use serde_json::{json, Map, Value};

use crate::amend::{outline, Outline, Section};
use crate::attribution::{self, Attribution, Direction, Entry};
use crate::canon::{canonical_bytes, hash_json};
use crate::cli::CliResult;
use crate::commit::{recover, under_locks, CommitReport};
use crate::compile::{head_states, NEVER_COMMITTED, SOURCE_CHANGED};
use crate::directive::{extract_cases, split_docs};
use crate::disk::{self, Store};
use crate::error::{error, error_payload, error_with, CompilerError, OutcomeCode, Result};
use crate::objects::{
    event_hash, event_json, lineage_over, module_state_json, snapshot_event, snapshot_hash,
    snapshot_json, state_write_key, transition_hash, transition_json, AttributionState, Footprint,
    ModuleState, Transition,
};
use crate::reanchor::{file_hash_hex, follow, Moved, Tracked};
use crate::source::{
    frontmatter_text, normalize_body, parse_source, SourceModule, SOURCE_EXTENSION,
};
use crate::staging::{
    display_path, record_dir, record_directory, record_meta, staged_records, sweep_record,
};
use crate::store_view::{get_blob, get_json, ObjectSource};
use crate::surface::{empty_surface_hash, surface_json};
use crate::transaction::PendingObject;
use crate::trees::tree_of;
use crate::workspace::{
    apply_step, covered_files, discover_sources, find_workspace_root, read_listed, write_file,
};

mod unexplained;

use unexplained::Marks;
pub use unexplained::{reaches, Gap};

/// What a module's prompt is to its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModuleKind {
    /// The prompt owns the code the module's target places.
    Generated,
    /// The prompt describes user-owned code its `covers` globs name.
    Anchored,
    /// The prompt is requirements text other modules satisfy.
    Spec,
}

impl ModuleKind {
    /// The frontmatter spelling, which is also the target position an anchored or
    /// spec state is recorded under.
    pub fn as_str(self) -> &'static str {
        match self {
            ModuleKind::Generated => "generated",
            ModuleKind::Anchored => "anchored",
            ModuleKind::Spec => "spec",
        }
    }

    /// Read a frontmatter spelling back, or `None` when it names no kind.
    pub fn from_name(name: &str) -> Option<ModuleKind> {
        [
            ModuleKind::Generated,
            ModuleKind::Anchored,
            ModuleKind::Spec,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == name)
    }
}

/// The kind a prompt's frontmatter declares.
pub fn kind_of(prompt_text: &str) -> Result<ModuleKind> {
    Ok(crate::source::declared_kind(prompt_text)?.0)
}

/// The covers globs a prompt's frontmatter declares, sorted.
pub fn covers_of(prompt_text: &str) -> Result<Vec<String>> {
    Ok(crate::source::declared_kind(prompt_text)?.1)
}

/// The transition a landing recorded and the snapshot it moved the head to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub transition: String,
    pub head: String,
}

/// The `kind` a staged anchored or spec record carries.
pub const LANDING_RECORD: &str = "landing";

/// The refusal code of a claim on a file the module does not cover.
const OUT_OF_COVER: &str = "attribution-out-of-cover";

const CLAIM_KEYS: [&str; 4] = ["direction", "lines", "path", "sentence"];

type States = BTreeMap<(String, String), String>;

/// A claim being landed: the position of its sentence, its path and its lines.
type ClaimRow = (usize, String, Option<(u32, u32)>);

/// One sentence of a prompt that code can answer to.
///
/// A heading, a docs fence, a code fence and a `::: test` block hold no such
/// sentence, so none of them can be claimed and none reads as an orphan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// The I-06 sentence id, positional against these exact bytes.
    pub id: String,
    /// The durable reference inside the module: `anchor/hash`, with `~n` only
    /// where the section repeats the sentence.
    pub reference: String,
    /// The reference as a store before contract 5 recorded it, its hash taken
    /// over the blanks after the sentence too.
    former: String,
    pub text: String,
    /// Lines of the prompt file, frontmatter included.
    pub lines: (u32, u32),
    /// Lines of the semantic body, the coordinate attribution speaks.
    pub body_lines: (u32, u32),
}

/// Every sentence of a prompt that code can answer to, in file order.
pub fn statements(path: &str, text: &str) -> Result<Vec<Statement>> {
    let front = frontmatter_text(path, text)?;
    let offset = front.matches('\n').count() as u32 + 2;
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let physical = normalize_body(
        unified
            .splitn(offset as usize + 1, '\n')
            .nth(offset as usize)
            .unwrap_or(""),
    );
    let split = split_docs(&physical).map_err(|err| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: {}", err.detail),
        )
    })?;
    let cases: Vec<(u32, u32)> = extract_cases(&split.semantic)
        .map(|cases| {
            cases
                .iter()
                .map(|case| (case.line_start, case.line_end))
                .collect()
        })
        .unwrap_or_default();
    let fences: Vec<(u32, u32)> = split
        .docs
        .iter()
        .map(|fence| (fence.line_start, fence.line_end))
        .collect();
    let mapped = semantic_lines(&physical, &split.semantic, &fences);

    let shape = outline(text);
    let hashes: Vec<String> = shape.sentences.iter().map(|one| one.hash.clone()).collect();
    let former: Vec<String> = shape
        .sentences
        .iter()
        .map(|one| napl_store::hash::content_hash(&text[one.start..one.end]))
        .collect();
    let mut out: Vec<Statement> = Vec::new();
    for (index, sentence) in shape.sentences.iter().enumerate() {
        if sentence.section.is_none() || !sentence.text.chars().any(char::is_alphanumeric) {
            continue;
        }
        let body: Vec<u32> = (sentence.line_start..=sentence.line_end)
            .filter_map(|line| mapped.get(&line.checked_sub(offset)?).copied())
            .filter(|line| {
                !cases
                    .iter()
                    .any(|(first, last)| first <= line && line <= last)
            })
            .collect();
        let (Some(first), Some(last)) = (body.first(), body.last()) else {
            continue;
        };
        out.push(Statement {
            id: sentence.id.clone(),
            reference: reference_of(&shape, &hashes, index),
            former: reference_of(&shape, &former, index),
            text: sentence.text.clone(),
            lines: (sentence.line_start, sentence.line_end),
            body_lines: (*first, *last),
        });
    }
    Ok(out)
}

/// The semantic line each non-blank physical body line became. The semantic body
/// is the physical one with docs fences and the blanks after them removed, so
/// walking both together never has to skip a line of prose.
fn semantic_lines(physical: &str, semantic: &str, fences: &[(u32, u32)]) -> BTreeMap<u32, u32> {
    let kept: Vec<&str> = semantic.lines().collect();
    let mut out: BTreeMap<u32, u32> = BTreeMap::new();
    let mut next = 0usize;
    for (index, line) in physical.lines().enumerate() {
        let at = index as u32 + 1;
        if fences
            .iter()
            .any(|(first, last)| *first <= at && at <= *last)
        {
            continue;
        }
        if kept.get(next) != Some(&line) {
            continue;
        }
        next += 1;
        if !line.is_empty() {
            out.insert(at, next as u32);
        }
    }
    out
}

/// The anchor records name a section by: the `{#id}` as its heading writes it,
/// also where the id breaks the rule and so sets no anchor, so that what an older
/// napl recorded still matches.
fn recorded_anchor(section: &Section) -> &str {
    section
        .title
        .rsplit_once("{#")
        .filter(|_| !section.explicit)
        .and_then(|(_, tail)| tail.strip_suffix('}'))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(&section.anchor)
}

/// The durable reference of one sentence: its section anchor and the first 16 hex
/// digits of its hash, with an ordinal only when the section repeats it.
fn reference_of(shape: &Outline, hashes: &[String], index: usize) -> String {
    let sentence = &shape.sentences[index];
    let anchor = sentence
        .section
        .map_or("", |section| recorded_anchor(&shape.sections[section]));
    let short = &hashes[index][..16];
    let twins: Vec<usize> = shape
        .sentences
        .iter()
        .enumerate()
        .filter(|(at, other)| other.section == sentence.section && hashes[*at].starts_with(short))
        .map(|(position, _)| position)
        .collect();
    match twins.iter().position(|position| *position == index) {
        Some(ordinal) if twins.len() > 1 => format!("{anchor}/{short}~{}", ordinal + 1),
        _ => format!("{anchor}/{short}"),
    }
}

/// The content identity of one section of a prompt and the file lines it spans,
/// or `None` when the prompt has no section under that anchor.
///
/// The section is its heading and everything under it, nested sections included,
/// normalized so an editor's trailing blanks never move it.
pub fn section_hash(text: &str, anchor: &str) -> Option<(String, (u32, u32))> {
    let shape = outline(text);
    let section = shape
        .sections
        .iter()
        .find(|section| recorded_anchor(section) == anchor)?;
    let line = |offset: usize| text[..offset].matches('\n').count() as u32 + 1;
    let body = &text[section.start..section.end];
    let first = line(section.start);
    let last = first + normalize_body(body).lines().count().max(1) as u32 - 1;
    Some((
        napl_store::hash::content_hash(&normalize_body(body)),
        (first, last),
    ))
}

/// Which sentence of the new prompt each sentence of the old one became.
struct Correspondence {
    /// The same text, in place or moved.
    same: Vec<Option<usize>>,
    /// The sentence standing where a rewritten one stood.
    rewritten: Vec<Option<usize>>,
}

/// Align two versions of a prompt sentence by sentence.
///
/// Equal texts align in order first, then any left over pair up wherever they
/// moved to. What is still unpaired between the same two neighbours pairs in
/// order as a rewrite, which is evidence only for a claim somebody states anew.
fn correspond(old: &[Statement], new: &[Statement]) -> Correspondence {
    let mut lengths = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for left in (0..old.len()).rev() {
        for right in (0..new.len()).rev() {
            lengths[left][right] = if old[left].text == new[right].text {
                lengths[left + 1][right + 1] + 1
            } else {
                lengths[left + 1][right].max(lengths[left][right + 1])
            };
        }
    }
    let mut same: Vec<Option<usize>> = vec![None; old.len()];
    let mut rewritten: Vec<Option<usize>> = vec![None; old.len()];
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    let mut gaps: Vec<(usize, usize, usize, usize)> = Vec::new();
    let (mut left, mut right) = (0usize, 0usize);
    let mut opened = (0usize, 0usize);
    while left < old.len() && right < new.len() {
        if old[left].text == new[right].text {
            gaps.push((opened.0, left, opened.1, right));
            same[left] = Some(right);
            taken.insert(right);
            left += 1;
            right += 1;
            opened = (left, right);
        } else if lengths[left + 1][right] >= lengths[left][right + 1] {
            left += 1;
        } else {
            right += 1;
        }
    }
    gaps.push((opened.0, old.len(), opened.1, new.len()));
    for (index, statement) in old.iter().enumerate() {
        if same[index].is_none() {
            let moved =
                (0..new.len()).find(|at| !taken.contains(at) && new[*at].text == statement.text);
            if let Some(at) = moved {
                same[index] = Some(at);
                taken.insert(at);
            }
        }
    }
    for (old_from, old_to, new_from, new_to) in gaps {
        let left_over: Vec<usize> = (old_from..old_to)
            .filter(|at| same[*at].is_none())
            .collect();
        let arrived: Vec<usize> = (new_from..new_to)
            .filter(|at| !taken.contains(at))
            .collect();
        for (from, to) in left_over.into_iter().zip(arrived) {
            rewritten[from] = Some(to);
        }
    }
    Correspondence { same, rewritten }
}

/// One claim as a landing recorded it: a sentence and the lines it claims, or the
/// whole file when it names none.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RecordedClaim {
    pub sentence: String,
    pub path: String,
    pub lines: Option<(u32, u32)>,
}

impl RecordedClaim {
    fn json(&self) -> Value {
        json!({"lines": lines_json(self.lines), "path": self.path, "sentence": self.sentence})
    }
}

/// A claim's code endpoint as I-06 spells it.
pub fn lines_json(lines: Option<(u32, u32)>) -> Value {
    lines.map_or_else(|| json!("file"), |(first, last)| json!([first, last]))
}

/// The committed state of one anchored or spec module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub state_key: String,
    pub prompt: String,
    pub claims: Vec<RecordedClaim>,
    /// Each covered file's content hash and the line map kept for it.
    pub coverage: BTreeMap<String, (String, String)>,
    /// The lines of each covered file the landing left unexplained, by path.
    pub unexplained: BTreeMap<String, Vec<(u32, u32)>>,
    /// The lines the landing left removed and unexplained, by path: the
    /// surviving line before each gap, or 1, and how many are gone.
    pub deleted: BTreeMap<String, Vec<Gap>>,
    /// Each satisfied section and the hash it had at the landing, null when it
    /// did not resolve then.
    pub satisfies: BTreeMap<String, Option<String>>,
}

/// The committed state of a module under one kind, if it has one.
pub fn recorded(
    source: &dyn ObjectSource,
    states: &States,
    kind: ModuleKind,
    module: &str,
) -> Result<Option<Recorded>> {
    let Some(state_key) = states.get(&(kind.as_str().to_string(), module.to_string())) else {
        return Ok(None);
    };
    let body = get_json(source, state_key, ObjectKind::ModuleState)?;
    let damaged = |what: &str| {
        error(
            OutcomeCode::StoreIntegrity,
            format!("module-state {state_key} of module {module:?} has a malformed {what}"),
        )
    };
    let text = |value: &Value, what: &str| {
        value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| damaged(what))
    };
    let mut claims: Vec<RecordedClaim> = Vec::new();
    for claim in body["claims"].as_array().cloned().unwrap_or_default() {
        claims.push(RecordedClaim {
            sentence: text(&claim["sentence"], "claim")?,
            path: text(&claim["path"], "claim")?,
            lines: match &claim["lines"] {
                Value::String(whole) if whole == "file" => None,
                pair => Some(line_pair(pair).ok_or_else(|| damaged("claim"))?),
            },
        });
    }
    let mut coverage: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut marked: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let mut deleted: BTreeMap<String, Vec<Gap>> = BTreeMap::new();
    for (path, entry) in body["coverage"].as_object().cloned().unwrap_or_default() {
        let marks = unexplained::read(&entry).ok_or_else(|| damaged("coverage"))?;
        if !marks.lines.is_empty() {
            marked.insert(path.clone(), marks.lines);
        }
        if !marks.gone.is_empty() {
            deleted.insert(path.clone(), marks.gone);
        }
        coverage.insert(
            path,
            (
                text(&entry["fileHash"], "coverage")?,
                text(&entry["lineMap"], "coverage")?,
            ),
        );
    }
    Ok(Some(Recorded {
        state_key: state_key.clone(),
        prompt: text(&body["prompt"], "prompt")?,
        claims,
        coverage,
        unexplained: marked,
        deleted,
        satisfies: body["satisfies"]
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|(reference, hash)| (reference, hash.as_str().map(str::to_string)))
            .collect(),
    }))
}

/// The committed state key of a module, whatever its kind: the generated state
/// under `target` first, then the anchored one, then the spec one.
pub fn state_of_any_kind<'a>(states: &'a States, target: &str, module: &str) -> Option<&'a String> {
    [
        target,
        ModuleKind::Anchored.as_str(),
        ModuleKind::Spec.as_str(),
    ]
    .into_iter()
    .find_map(|under| states.get(&(under.to_string(), module.to_string())))
}

/// One recorded claim beside where its two ends stand now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveClaim {
    pub recorded: RecordedClaim,
    /// The position of its sentence in the working prompt, or `None` when the
    /// prompt no longer says it.
    pub statement: Option<usize>,
    /// Where its lines are now, or `None` when no fingerprint carried them.
    pub place: Option<Tracked>,
}

/// A module's committed state read against a prompt and the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub statements: Vec<Statement>,
    pub claims: Vec<LiveClaim>,
    pub moved: BTreeMap<String, Moved>,
    /// The changed lines no claim was landed for, by path: the marks earlier
    /// landings recorded where they stand now, and every change since. `None`
    /// stands for a whole file no landing recorded.
    pub unexplained: BTreeMap<String, Vec<Option<(u32, u32)>>>,
    /// The covered lines removed since a claim last explained them, by path: the
    /// surviving line before each gap, or 1, and how many are gone.
    pub deleted: BTreeMap<String, Vec<Gap>>,
}

impl Observed {
    /// The claims both of whose ends still stand, each with its sentence.
    pub fn live(&self) -> impl Iterator<Item = (&Statement, &Tracked)> {
        self.claims
            .iter()
            .filter_map(|claim| Some((&self.statements[claim.statement?], claim.place.as_ref()?)))
    }
}

/// Follow a module's claims from its last landing to a prompt text and the files
/// on disk. Nothing is written, so a reader and a landing see the same answer.
/// The answer follows from the arguments: the store's own head is never asked.
pub fn observe(
    store: &Store,
    path: &str,
    text: &str,
    current: &BTreeMap<String, Vec<u8>>,
    recorded: &Recorded,
) -> Result<Observed> {
    let working = statements(path, text)?;
    let committed_text = crate::staging::committed_prompt(store, &recorded.prompt, path)?;
    let committed = statements(path, &committed_text)?;
    let matched = correspond(&committed, &working);
    let mut claims: Vec<LiveClaim> = recorded
        .claims
        .iter()
        .map(|claim| LiveClaim {
            recorded: claim.clone(),
            statement: committed
                .iter()
                .position(|statement| {
                    [&statement.reference, &statement.former].contains(&&claim.sentence)
                })
                .and_then(|at| matched.same[at]),
            place: None,
        })
        .collect();
    let standing: Vec<usize> = (0..claims.len())
        .filter(|at| claims[*at].statement.is_some())
        .collect();
    let tracked: Vec<Tracked> = standing
        .iter()
        .map(|at| Tracked {
            path: claims[*at].recorded.path.clone(),
            lines: claims[*at].recorded.lines,
        })
        .collect();
    let hashes: BTreeMap<String, String> = recorded
        .coverage
        .iter()
        .map(|(path, (hash, _))| (path.clone(), hash.clone()))
        .collect();
    let mut followed = follow(
        &hashes,
        &|path| line_map_of(store, recorded, path),
        current,
        &tracked,
    )?;
    for (at, place) in standing.into_iter().zip(followed.placed) {
        claims[at].place = place;
    }
    let covers = covers_of(text)?;
    let carried =
        unexplained::carried_over(recorded, current, &covers, &claims, &mut followed.moved);
    let found =
        unexplained::observed(store, recorded, current, &covers, &carried, &followed.moved)?;
    Ok(Observed {
        statements: working,
        claims,
        moved: followed.moved,
        unexplained: found.unexplained,
        deleted: found.deleted,
    })
}

/// The covered files of a module that a landing saw and that are gone since,
/// with text no claim has explained the removal of.
pub(crate) fn gone_files(
    workspace: &Path,
    source: &SourceModule,
    text: &str,
) -> Result<BTreeSet<String>> {
    let store = disk::open(workspace);
    let states = head_states(&store, store.head()?.as_deref())?;
    let Some(recorded) = recorded(&store, &states, source.kind, &source.module)? else {
        return Ok(BTreeSet::new());
    };
    let current = covered_files(workspace, &source.covers)?;
    let observed = observe(&store, &source.path, text, &current, &recorded)?;
    Ok(gone_of(&observed, &current))
}

fn gone_of(observed: &Observed, current: &BTreeMap<String, Vec<u8>>) -> BTreeSet<String> {
    observed
        .deleted
        .keys()
        .filter(|path| !current.contains_key(*path))
        .cloned()
        .collect()
}

fn line_map_of(store: &Store, recorded: &Recorded, path: &str) -> Result<LineMap> {
    let missing = || {
        error(
            OutcomeCode::StoreIntegrity,
            format!("the line map recorded for {path:?} is missing or damaged"),
        )
    };
    let (_, name) = recorded.coverage.get(path).ok_or_else(missing)?;
    let bytes = store.envelope(name)?.ok_or_else(missing)?;
    object::decode(&bytes)
        .map(|decoded| decoded.map)
        .map_err(|_| missing())
}

fn line_pair(value: &Value) -> Option<(u32, u32)> {
    let [first, last] = value.as_array()?.as_slice() else {
        return None;
    };
    let read = |line: &Value| line.as_u64().and_then(|line| u32::try_from(line).ok());
    let (first, last) = (read(first)?, read(last)?);
    (first >= 1 && first <= last).then_some((first, last))
}

/// One claim a landing did not carry, and which end let go.
fn lost_json(claim: &LiveClaim) -> Value {
    let mut out = claim.recorded.json();
    out["reason"] = json!(if claim.statement.is_none() {
        "sentence-changed"
    } else {
        "code-changed"
    });
    out
}

/// What a supplied claim may name: the prompt it lands with, and the versions of
/// it a sentence id may have been read from.
struct ClaimBasis<'a> {
    gone: &'a BTreeSet<String>,
    module: &'a str,
    covers: &'a [String],
    current: &'a BTreeMap<String, Vec<u8>>,
    statements: &'a [Statement],
    earlier: Vec<Vec<Statement>>,
}

impl ClaimBasis<'_> {
    fn refuse(&self, code: &str, at: String, why: String) -> CompilerError {
        error_with(
            match code {
                "usage" => OutcomeCode::Usage,
                "reference-unresolvable" => OutcomeCode::ReferenceUnresolvable,
                _ => OutcomeCode::InvalidCandidate,
            },
            format!("module {:?}: {at}: {why}", self.module),
            json!({"claimContract": claim_contract(), "module": self.module, "refusal": code, "where": at}),
        )
    }

    /// The sentences and the code one supplied claim names.
    fn resolve(&self, index: usize, claim: &Value) -> Result<Vec<(usize, Tracked)>> {
        let at = format!("claims[{index}]");
        let Some(map) = claim.as_object() else {
            return Err(self.refuse(
                "usage",
                at,
                "a claim is an object with sentence, path and lines".into(),
            ));
        };
        if let Some(extra) = map.keys().find(|key| !CLAIM_KEYS.contains(&key.as_str())) {
            return Err(self.refuse(
                "usage",
                format!("{at}.{extra}"),
                "a claim has no such member".into(),
            ));
        }
        if map
            .get("direction")
            .is_some_and(|direction| direction != "prompt_to_code")
        {
            return Err(self.refuse(
                "usage",
                format!("{at}.direction"),
                "direction is prompt_to_code".into(),
            ));
        }
        let sentences = self.sentences(format!("{at}.sentence"), map)?;
        let path = self.path(format!("{at}.path"), map)?;
        let lines = self.lines(format!("{at}.lines"), map, &path)?;
        Ok(sentences
            .into_iter()
            .map(|sentence| {
                (
                    sentence,
                    Tracked {
                        path: path.clone(),
                        lines,
                    },
                )
            })
            .collect())
    }

    fn sentences(&self, at: String, map: &Map<String, Value>) -> Result<Vec<usize>> {
        let found: Vec<usize> = match map.get("sentence") {
            Some(Value::String(named)) => self.sentence(named).into_iter().collect(),
            Some(Value::Object(range)) => {
                let Some((first, last)) = range.get("promptLines").and_then(line_pair) else {
                    return Err(self.refuse(
                        "usage",
                        at,
                        "promptLines is a pair [first, last] of 1-based lines of the prompt file"
                            .into(),
                    ));
                };
                (0..self.statements.len())
                    .filter(|index| {
                        let (from, to) = self.statements[*index].lines;
                        from <= last && first <= to
                    })
                    .collect()
            }
            _ => return Err(self.refuse(
                "usage",
                at,
                "sentence is a sentence id, a durable reference or {promptLines: [first, last]}"
                    .into(),
            )),
        };
        if found.is_empty() {
            return Err(self.refuse(
                "reference-unresolvable",
                at,
                format!(
                    "{} names no sentence of the prompt being landed",
                    map["sentence"]
                ),
            ));
        }
        Ok(found)
    }

    fn sentence(&self, named: &str) -> Option<usize> {
        let bare = named
            .strip_prefix(self.module)
            .and_then(|rest| rest.strip_prefix('#'))
            .unwrap_or(named);
        let holds = |statement: &Statement| statement.id == named || statement.reference == bare;
        self.statements.iter().position(holds).or_else(|| {
            self.earlier.iter().find_map(|old| {
                let at = old.iter().position(holds)?;
                let matched = correspond(old, self.statements);
                matched.same[at].or(matched.rewritten[at])
            })
        })
    }

    fn path(&self, at: String, map: &Map<String, Value>) -> Result<String> {
        let Some(path) = map.get("path").and_then(Value::as_str) else {
            return Err(self.refuse("usage", at, "path is a workspace-relative code file".into()));
        };
        if self.current.contains_key(path) || self.gone.contains(path) {
            return Ok(path.to_string());
        }
        Err(self.refuse(
            OUT_OF_COVER,
            at,
            format!(
                "{path:?} is not a text file the module covers; its covers globs are {}",
                self.covers.join(", ")
            ),
        ))
    }

    fn lines(
        &self,
        at: String,
        map: &Map<String, Value>,
        path: &str,
    ) -> Result<Option<(u32, u32)>> {
        match map.get("lines") {
            Some(Value::String(whole)) if whole == "file" => Ok(None),
            Some(pair @ Value::Array(_)) => {
                let bytes = self.current.get(path).map_or(&[][..], Vec::as_slice);
                if bytes.is_empty() {
                    return Err(self.refuse(
                        "reference-unresolvable",
                        at,
                        format!("{path} is deleted or empty, so {pair} is not a line range of it; claim it with \"lines\": \"file\""),
                    ));
                }
                let count = LineMap::from_bytes(bytes, Syntax::Text).len();
                match line_pair(pair).filter(|(_, last)| *last as usize <= count) {
                    Some(range) => Ok(Some(range)),
                    None => Err(self.refuse(
                        "reference-unresolvable",
                        at,
                        format!("{pair} is not a line range of {path}, which has {count} lines"),
                    )),
                }
            }
            _ => Err(self.refuse(
                "usage",
                at,
                "lines is \"file\" or a pair [first, last] of 1-based lines".into(),
            )),
        }
    }
}

/// The claims file contract, carried by every refusal a claim earns.
fn claim_contract() -> Value {
    json!({
        "example": [
            {"lines": [12, 18], "path": "app/refunds.py", "sentence": {"promptLines": [9, 9]}},
            {"lines": "file", "path": "app/ledger.py", "sentence": "ledger/3f1c0a7e5b2d49c8"},
        ],
        "fields": {
            "direction": "optional, always prompt_to_code",
            "lines": "\"file\" or a pair [first, last] of 1-based inclusive lines of the file as it stands",
            "path": "a workspace-relative text file the module's covers globs match; one the last landing saw and that is deleted takes \"file\" lines only",
            "sentence": "a sentence id, a durable reference anchor/hash, or {promptLines: [first, last]} in lines of the prompt file",
        },
        "flag": "--attribution",
        "shape": "a JSON array of claims, or an object holding one under `claims`",
    })
}

/// A landing worked out in full before any lock is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Prepared {
    module: String,
    kind: ModuleKind,
    prompt_path: String,
    prompt: String,
    base: Option<String>,
    state: String,
    transition: String,
    objects: Vec<PendingObject>,
    report: Value,
}

fn pending(kind: ObjectKind, value: &Value) -> PendingObject {
    let (name, payload) = hash_json(kind, value);
    PendingObject {
        name,
        kind,
        payload,
    }
}

fn pending_bytes(kind: ObjectKind, payload: Vec<u8>) -> PendingObject {
    PendingObject {
        name: object_name(kind, &payload),
        kind,
        payload,
    }
}

/// Which recorded claims a landing carries over: those of the sentences the
/// supplied claims do not name, or every one that still stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carry {
    Unnamed,
    Every,
}

/// Derive everything a landing publishes: the claims that carry over, the claims
/// supplied, one line map per covered file whose content is new, and the state
/// and transition naming them.
fn prepare(
    workspace: &Path,
    store: &Store,
    sources: &[SourceModule],
    parsed: &SourceModule,
    text: &str,
    supplied: &[Value],
    carry: Carry,
) -> Result<Prepared> {
    let module = parsed.module.as_str();
    let kind = parsed.kind;
    let states = head_states(store, store.head()?.as_deref())?;
    refuse_generated_tenancy(&states, module, kind)?;
    let base = recorded(store, &states, kind, module)?;
    let current = covered_files(workspace, &parsed.covers)?;
    let landed = statements(&parsed.path, text)?;
    if kind == ModuleKind::Spec && !supplied.is_empty() {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!("module {module:?} is a spec module, which describes no code, so it takes no claims"),
        ));
    }

    let observed = match &base {
        Some(base) => Some(observe(store, &parsed.path, text, &current, base)?),
        None => None,
    };
    let mut earlier: Vec<Vec<Statement>> = Vec::new();
    if let Some(on_disk) = std::fs::read_to_string(workspace.join(&parsed.path))
        .ok()
        .filter(|on_disk| on_disk != text)
    {
        earlier.push(statements(&parsed.path, &on_disk)?);
    }
    if let Some(base) = &base {
        let committed = crate::staging::committed_prompt(store, &base.prompt, module)?;
        earlier.push(statements(&parsed.path, &committed)?);
    }
    let removed = observed
        .as_ref()
        .map(|observed| gone_of(observed, &current))
        .unwrap_or_default();
    let basis = ClaimBasis {
        gone: &removed,
        module,
        covers: &parsed.covers,
        current: &current,
        statements: &landed,
        earlier,
    };
    let mut claims: BTreeSet<ClaimRow> = BTreeSet::new();
    for (index, claim) in supplied.iter().enumerate() {
        for (statement, place) in basis.resolve(index, claim)? {
            claims.insert((statement, place.path, place.lines));
        }
    }
    let supplied: Vec<(String, Option<(u32, u32)>)> = claims
        .iter()
        .map(|(_, path, lines)| (path.clone(), *lines))
        .collect();
    claims.retain(|(_, path, _)| current.contains_key(path));
    let adopted = match &base {
        Some(base) => adopted_files(workspace, store, base, module, &current)?,
        None => BTreeSet::new(),
    };
    let restated: BTreeSet<usize> = match carry {
        Carry::Unnamed => claims.iter().map(|(statement, _, _)| *statement).collect(),
        Carry::Every => BTreeSet::new(),
    };
    let mut lost: Vec<Value> = Vec::new();
    for claim in observed.iter().flat_map(|observed| &observed.claims) {
        match (claim.statement, &claim.place) {
            (Some(statement), _) if restated.contains(&statement) => {}
            (Some(statement), Some(place)) => {
                claims.insert((statement, place.path.clone(), place.lines));
            }
            _ => lost.push(lost_json(claim)),
        }
    }

    let mut objects = vec![
        pending_bytes(ObjectKind::Blob, text.as_bytes().to_vec()),
        pending_bytes(ObjectKind::Blob, parsed.normalized_body.as_bytes().to_vec()),
        pending(
            ObjectKind::Surface,
            &surface_json(module, kind.as_str(), &[]),
        ),
    ];
    let prompt = objects[0].name.clone();
    let tree = tree_of(&BTreeMap::new())?;
    for object in tree.objects.values() {
        objects.push(pending(
            ObjectKind::Tree,
            &serde_json::to_value(object).map_err(|err| {
                error(
                    OutcomeCode::StoreIntegrity,
                    format!("the empty tree does not serialize: {err}"),
                )
            })?,
        ));
    }

    let mut coverage = Map::new();
    let nothing = Vec::new();
    let absent = removed.iter().map(|path| (path, &nothing));
    for (path, bytes) in current.iter().chain(absent) {
        let map = LineMap::from_bytes(bytes, Syntax::of_path(path));
        let line_map = pending_bytes(
            ObjectKind::LineMap,
            object::payload(&map, &object::file_hash(bytes)),
        );
        let whole = (1, map.len() as u32);
        let changed = observed.as_ref().filter(|observed| {
            let arrived = observed.moved.get(path) == Some(&Moved::New);
            !(arrived && adopted.contains(path))
        });
        let lines: Vec<(u32, u32)> = changed
            .and_then(|observed| observed.unexplained.get(path))
            .into_iter()
            .flatten()
            .map(|lines| lines.unwrap_or(whole))
            .filter(|(first, last)| first <= last)
            .collect();
        let gone = changed
            .and_then(|observed| observed.deleted.get(path))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let claimed: Vec<Option<(u32, u32)>> = supplied
            .iter()
            .filter(|(claimed, _)| claimed == path)
            .map(|(_, lines)| *lines)
            .collect();
        let mut entry = json!({"fileHash": file_hash_hex(bytes), "lineMap": line_map.name});
        let marks = Marks {
            lines: unexplained::without(&lines, &claimed),
            gone: unexplained::still_gone(gone, &claimed),
        };
        if marks.is_empty() && removed.contains(path) {
            continue;
        }
        unexplained::write(&mut entry, &marks);
        coverage.insert(path.clone(), entry);
        objects.push(line_map);
    }

    let record = attribution_record(module, kind, &landed, &claims);
    let attribution = record.as_ref().map(|record| AttributionState {
        record: attribution::record_hash(record),
        prompt_hash: parsed.normalized_source_hash.clone(),
        stale: false,
    });
    if let Some(record) = &record {
        objects.push(pending_bytes(
            ObjectKind::Blob,
            attribution::to_yaml(record),
        ));
    }

    let mut body = module_state_json(&ModuleState {
        module: module.to_string(),
        target: kind.as_str().to_string(),
        input_key: None,
        slice_hash: None,
        surface_hash: empty_surface_hash(module, kind.as_str()),
        output_tree: tree.root,
        attribution,
        prompt: Some(prompt.clone()),
        prompt_path: Some(parsed.path.clone()),
    });
    if kind == ModuleKind::Anchored {
        let rows: Vec<Value> = claims
            .iter()
            .map(|(statement, path, lines)| {
                RecordedClaim {
                    sentence: landed[*statement].reference.clone(),
                    path: path.clone(),
                    lines: *lines,
                }
                .json()
            })
            .collect();
        body["claims"] = Value::Array(rows);
        body["coverage"] = Value::Object(coverage);
    }
    if !parsed.satisfies.is_empty() {
        let mut satisfied = Map::new();
        for reference in &parsed.satisfies {
            let now = satisfied_section(workspace, sources, reference).map(|(_, hash, _)| hash);
            satisfied.insert(reference.clone(), json!(now));
        }
        body["satisfies"] = Value::Object(satisfied);
    }
    let state = pending(ObjectKind::ModuleState, &body);
    let transition = Transition {
        module: module.to_string(),
        target: kind.as_str().to_string(),
        input_key: String::new(),
        base_state_key: base
            .as_ref()
            .map(|base| base.state_key.clone())
            .unwrap_or_default(),
        new_state: state.name.clone(),
        receipt: String::new(),
        surface: empty_surface_hash(module, kind.as_str()),
        footprint: Footprint {
            read_set: vec![format!("prompt:{prompt}")],
            write_set: vec![state_write_key(kind.as_str(), module)],
            derived_projections: Vec::new(),
            install_paths: Vec::new(),
        },
        kind: Some(kind.as_str().to_string()),
        prompt: Some(prompt.clone()),
    };
    let claimed: BTreeSet<usize> = claims.iter().map(|(statement, _, _)| *statement).collect();
    let orphans: Vec<&str> = landed
        .iter()
        .enumerate()
        .filter(|(index, _)| kind == ModuleKind::Anchored && !claimed.contains(index))
        .map(|(_, statement)| statement.reference.as_str())
        .collect();
    let report = json!({
        "claims": claims.len() as u64,
        "coveredFiles": current.len() as u64,
        "lostClaims": lost,
        "orphanSentences": orphans,
    });
    let state_name = state.name.clone();
    objects.push(state);
    objects.push(pending(
        ObjectKind::Transition,
        &transition_json(&transition),
    ));
    Ok(Prepared {
        module: module.to_string(),
        kind,
        prompt_path: parsed.path.clone(),
        prompt,
        base: base.map(|base| base.state_key),
        state: state_name,
        transition: transition_hash(&transition),
        objects,
        report,
    })
}

/// The files a landing takes in only because it widened `covers`: the globs the
/// module last landed with do not match them, so their code is not a change.
fn adopted_files(
    workspace: &Path,
    store: &Store,
    base: &Recorded,
    module: &str,
    current: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeSet<String>> {
    let arrived: Vec<&String> = current
        .keys()
        .filter(|path| !base.coverage.contains_key(*path))
        .collect();
    if arrived.is_empty() {
        return Ok(BTreeSet::new());
    }
    let committed = crate::staging::committed_prompt(store, &base.prompt, module)?;
    let before = covered_files(workspace, &covers_of(&committed)?)?;
    Ok(arrived
        .into_iter()
        .filter(|path| !before.contains_key(*path))
        .cloned()
        .collect())
}

/// The claims as an attribution record, the shape every reader of references
/// already reads, or `None` when there are none.
fn attribution_record(
    module: &str,
    kind: ModuleKind,
    landed: &[Statement],
    claims: &BTreeSet<ClaimRow>,
) -> Option<Attribution> {
    if claims.is_empty() {
        return None;
    }
    let entries: Vec<Entry> = claims
        .iter()
        .map(|(statement, path, lines)| {
            let (prompt_start, prompt_end) = landed[*statement].body_lines;
            let (line_start, line_end) = lines.unwrap_or((1, 1));
            Entry {
                prompt_start,
                prompt_end,
                file: Some(path.clone()),
                line_start,
                line_end,
                direction: Direction::PromptToCode,
                whole_file: lines.is_none(),
                ..Entry::default()
            }
        })
        .collect();
    Some(Attribution {
        module: module.to_string(),
        target: kind.as_str().to_string(),
        stale: false,
        entries,
    })
}

/// One anchored or spec module's state where both sides of a merge landed it.
pub(crate) struct Rejoined {
    pub body: Value,
    pub objects: Vec<PendingObject>,
}

type JoinedClaim = (String, String, Option<(u32, u32)>);

fn joined_claims(body: &Value) -> BTreeSet<JoinedClaim> {
    body["claims"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|claim| {
            let lines = match &claim["lines"] {
                Value::String(whole) if whole == "file" => None,
                pair => Some(line_pair(pair)?),
            };
            Some((
                claim["sentence"].as_str()?.to_string(),
                claim["path"].as_str()?.to_string(),
                lines,
            ))
        })
        .collect()
}

fn three_way<'a>(
    base: Option<&'a Value>,
    ours: Option<&'a Value>,
    theirs: Option<&'a Value>,
) -> Option<Option<&'a Value>> {
    if ours == theirs || theirs == base {
        Some(ours)
    } else if ours == base {
        Some(theirs)
    } else {
        None
    }
}

fn joined_entries<'a>(
    sides: [&'a Value; 3],
    member: &str,
    keys: impl IntoIterator<Item = &'a String>,
    settle: impl Fn(&str) -> Option<Option<Value>>,
) -> std::result::Result<Map<String, Value>, String> {
    let [base, ours, theirs] = sides;
    let mut out = Map::new();
    for key in keys {
        let entry = three_way(
            base[member].get(key),
            ours[member].get(key),
            theirs[member].get(key),
        )
        .map(Option::<&Value>::cloned)
        .or_else(|| settle(key))
        .ok_or_else(|| key.clone())?;
        if let Some(entry) = entry {
            out.insert(key.clone(), entry);
        }
    }
    Ok(out)
}

fn members_of<'a>(sides: [&'a Value; 3], member: &str) -> BTreeSet<&'a String> {
    sides
        .into_iter()
        .filter_map(|side| side[member].as_object())
        .flat_map(|map| map.keys())
        .collect()
}

/// The join of the base, ours and theirs states of a module both sides landed,
/// with `text` the merged prompt. A claim or covered file one side changed is
/// taken from that side; a claim must be held by a side that saw the file as the
/// join keeps it, and a claim whose sentence did not survive is dropped. The
/// reason a join is impossible is returned instead.
pub(crate) fn rejoin(
    module: &str,
    kind: ModuleKind,
    prompt_path: &str,
    text: &str,
    sides: [&Value; 3],
) -> std::result::Result<Rejoined, String> {
    let [base, ours, theirs] = sides;
    let parsed = parse_source(prompt_path, text).map_err(|err| err.detail)?;
    let satisfies = joined_entries(sides, "satisfies", members_of(sides, "satisfies"), |_| None)
        .map_err(|reference| format!("both sides landed against a different {reference}"))?;
    let landed = statements(prompt_path, text).map_err(|err| err.detail)?;
    let [was, mine, yours] = [
        joined_claims(base),
        joined_claims(ours),
        joined_claims(theirs),
    ];
    let mut kept: BTreeSet<JoinedClaim> = mine.intersection(&yours).cloned().collect();
    kept.extend(mine.difference(&was).cloned());
    kept.extend(yours.difference(&was).cloned());
    let surviving: BTreeSet<JoinedClaim> = kept
        .iter()
        .filter(|(sentence, _, _)| landed.iter().any(|one| one.reference == *sentence))
        .cloned()
        .collect();
    let settled = |path: &str| match (ours["coverage"].get(path), theirs["coverage"].get(path)) {
        (Some(left), Some(right)) => {
            unexplained::joined(path, [left, right], [&mine, &yours], &surviving).map(Some)
        }
        (Some(only), None) | (None, Some(only)) => {
            (only["fileHash"] == file_hash_hex(b"").as_str()).then_some(None)
        }
        (None, None) => None,
    };
    let coverage = joined_entries(sides, "coverage", members_of(sides, "coverage"), settled)
        .map_err(|path| format!("both sides changed the covered file {path}"))?;
    let mut claims: BTreeSet<ClaimRow> = BTreeSet::new();
    for claim in &kept {
        let (sentence, path, lines) = claim;
        let joined = coverage.get(path).map(|entry| &entry["fileHash"]);
        let seen = |side: &Value, held: &BTreeSet<JoinedClaim>| {
            let file = side["coverage"].get(path).map(|entry| &entry["fileHash"]);
            held.contains(claim) && file == joined
        };
        if !seen(ours, &mine) && !seen(theirs, &yours) {
            return Err(format!(
                "a claim on {path} was made against another version of the file"
            ));
        }
        if let Some(statement) = landed.iter().position(|one| one.reference == *sentence) {
            claims.insert((statement, path.clone(), *lines));
        }
    }
    let record = attribution_record(module, kind, &landed, &claims);
    let mut objects = vec![
        pending_bytes(ObjectKind::Blob, text.as_bytes().to_vec()),
        pending_bytes(ObjectKind::Blob, parsed.normalized_body.as_bytes().to_vec()),
    ];
    if let Some(record) = &record {
        objects.push(pending_bytes(
            ObjectKind::Blob,
            attribution::to_yaml(record),
        ));
    }
    let named = |key: &str| base[key].as_str().unwrap_or_default().to_string();
    let mut body = module_state_json(&ModuleState {
        module: module.to_string(),
        target: kind.as_str().to_string(),
        input_key: None,
        slice_hash: None,
        surface_hash: named("surfaceHash"),
        output_tree: named("outputTree"),
        attribution: record.as_ref().map(|record| AttributionState {
            record: attribution::record_hash(record),
            prompt_hash: parsed.normalized_source_hash.clone(),
            stale: false,
        }),
        prompt: Some(objects[0].name.clone()),
        prompt_path: Some(parsed.path.clone()),
    });
    if kind == ModuleKind::Anchored {
        body["claims"] = claims
            .iter()
            .map(|(statement, path, lines)| {
                RecordedClaim {
                    sentence: landed[*statement].reference.clone(),
                    path: path.clone(),
                    lines: *lines,
                }
                .json()
            })
            .collect::<Vec<Value>>()
            .into();
        body["coverage"] = Value::Object(coverage);
    }
    if !satisfies.is_empty() {
        body["satisfies"] = Value::Object(satisfies);
    }
    Ok(Rejoined { body, objects })
}

/// A module with generated output keeps it until its tenancy ends: a state under
/// another kind beside it would have two owners answering for one module.
fn refuse_generated_tenancy(states: &States, module: &str, kind: ModuleKind) -> Result<()> {
    let held = crate::target::builtin_target_names()
        .into_iter()
        .find(|target| states.contains_key(&(target.clone(), module.to_string())));
    match held {
        None => Ok(()),
        Some(target) => Err(error_with(
            OutcomeCode::InvalidCandidate,
            format!(
                "module {module:?} holds committed output for target {target:?} and now declares `kind: {}`; end that tenancy with `napl remove {module} --target {target}` first, keeping a copy of the files you mean to go on owning",
                kind.as_str()
            ),
            json!({"module": module, "target": target, "teaches": format!("napl remove {module} --target {target}")}),
        )),
    }
}

/// The spec prompt, the current hash and the file lines of a `module#anchor`, or
/// `None` when no spec module in the workspace has that section.
pub fn satisfied_section<'a>(
    workspace: &Path,
    sources: &'a [SourceModule],
    reference: &str,
) -> Option<(&'a SourceModule, String, (u32, u32))> {
    let (module, anchor) = reference.split_once('#')?;
    let spec = sources
        .iter()
        .find(|source| source.module == module && source.kind == ModuleKind::Spec)?;
    let text = std::fs::read_to_string(workspace.join(&spec.path)).ok()?;
    let (hash, lines) = section_hash(&text, anchor)?;
    Some((spec, hash, lines))
}

/// Move the store to a prepared landing in one guarded transaction, writing the
/// prompt file as its one install step when asked.
fn install(
    workspace: &Path,
    store: &Store,
    landing: &Prepared,
    write_prompt: bool,
) -> Result<Landing> {
    for object in &landing.objects {
        disk::publish(store, object.kind, &object.payload, &landing.transition)?;
    }
    let steps = if write_prompt {
        vec![InstallStep::WriteFile {
            path: landing.prompt_path.clone(),
            hash: landing.prompt.clone(),
            mode: napl_store::store_tree::FILE_MODE,
        }]
    } else {
        Vec::new()
    };
    let head = under_locks(store, landing.kind.as_str(), &landing.module, || {
        swap(
            workspace,
            store,
            landing.kind,
            &landing.module,
            landing.base.as_deref(),
            Some(&landing.state),
            &landing.transition,
            steps,
        )
    })?;
    Ok(Landing {
        transition: landing.transition.clone(),
        head,
    })
}

#[allow(clippy::too_many_arguments)]
fn swap(
    workspace: &Path,
    store: &Store,
    kind: ModuleKind,
    module: &str,
    base: Option<&str>,
    next: Option<&str>,
    transition: &str,
    steps: Vec<InstallStep>,
) -> Result<String> {
    let head = store.head()?;
    let mut states = head_states(store, head.as_deref())?;
    let key = (kind.as_str().to_string(), module.to_string());
    if states.get(&key).map(String::as_str) != base {
        return Err(error(
            OutcomeCode::WriteConflict,
            format!(
                "module {module:?} moved under this landing; re-run `napl add --module {module}`"
            ),
        ));
    }
    for other in [ModuleKind::Anchored, ModuleKind::Spec] {
        states.remove(&(other.as_str().to_string(), module.to_string()));
    }
    if let Some(next) = next {
        states.insert(key, next.to_string());
    }
    let parents: Vec<String> = match head.as_deref() {
        Some(snapshot) => vec![snapshot_event(store, snapshot)?],
        None => Vec::new(),
    };
    let event = event_hash(transition, &parents);
    let lineage = lineage_over(store, &Vec::from_iter(head.as_deref()))?;
    let snapshot = snapshot_hash(&event, &states, &lineage);
    for object in [
        pending(ObjectKind::Event, &event_json(transition, &parents)),
        pending(
            ObjectKind::Snapshot,
            &snapshot_json(&event, &states, &lineage),
        ),
    ] {
        disk::publish(store, object.kind, &object.payload, transition)?;
    }
    let marker = CommitMarker {
        domain: module.to_string(),
        owner: transition.to_string(),
        snapshot: snapshot.clone(),
        steps,
    };
    disk::write_marker(store, &marker)?;
    disk::compare_and_set_head(store, head.as_deref(), &snapshot)?;
    for step in &marker.steps {
        apply_step(workspace, step, &|hash| get_blob(store, hash))?;
    }
    disk::delete_marker(store, &snapshot)?;
    Ok(snapshot)
}

/// Land an anchored or spec module: write its prompt file and move the store to
/// it, claims and line maps included, in one guarded transaction.
///
/// `claims` are I-06 claims. A sentence they name takes exactly the claims given
/// here; every other sentence keeps the claims its lines still carry.
pub fn land(
    workspace: &Path,
    module: &str,
    prompt_text: &str,
    claims: &[Value],
) -> Result<Landing> {
    land_carrying(workspace, module, prompt_text, claims, Carry::Unnamed)
}

/// Land as `land` does and keep every claim that still stands, those of the
/// sentences `claims` name included.
///
/// Only `claims` explain a changed line: one that an older claim holds stays
/// unexplained while that claim stays whole.
pub fn land_adding(
    workspace: &Path,
    module: &str,
    prompt_text: &str,
    claims: &[Value],
) -> Result<Landing> {
    land_carrying(workspace, module, prompt_text, claims, Carry::Every)
}

fn land_carrying(
    workspace: &Path,
    module: &str,
    prompt_text: &str,
    claims: &[Value],
    carry: Carry,
) -> Result<Landing> {
    let sources = discover_sources(workspace)?;
    let known = sources
        .iter()
        .find(|source| source.module == module)
        .ok_or_else(|| {
            error(
                OutcomeCode::MappingIntegrity,
                format!("module {module:?} has no prompt file in the workspace"),
            )
        })?;
    let parsed = parse_source(&known.path, prompt_text)?;
    if parsed.module != module {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "the prompt declares module {:?} but the landing names {module:?}",
                parsed.module
            ),
        ));
    }
    if parsed.kind == ModuleKind::Generated {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!("module {module:?} is generated, and a generated module lands with its code through `napl add` and `napl commit`"),
        ));
    }
    let store = disk::init(workspace)?;
    recover(&store)?;
    let publication = disk::hold_publication(&store)?;
    let landing = prepare(
        workspace,
        &store,
        &sources,
        &parsed,
        prompt_text,
        claims,
        carry,
    )?;
    let landed = install(workspace, &store, &landing, true)?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?;
    Ok(landed)
}

/// The name a committed state has when only the contract it was written under is
/// brought up to this one, and the prompt path it lacks is filled in, so a
/// landing that changes nothing else reads as none.
fn restamped(store: &Store, state: &str, prompt_path: &str) -> Result<String> {
    let mut body = get_json(store, state, ObjectKind::ModuleState)?;
    body["contractVersion"] = json!(crate::version::CONTRACT_VERSION);
    if body.get("promptPath").is_none() {
        body["promptPath"] = json!(prompt_path);
    }
    Ok(pending(ObjectKind::ModuleState, &body).name)
}

/// `napl add` for an anchored or spec module: work the landing out against the
/// working tree as it stands and stage it whole.
///
/// The record holds every object the landing publishes, the line maps included,
/// so an edit made between add and commit changes nothing commit installs.
pub fn stage(
    workspace: &Path,
    prompt: &SourceModule,
    claims_path: Option<&Path>,
    check: bool,
) -> Result<Value> {
    let store = disk::open(workspace);
    let sources = discover_sources(workspace)?;
    let full = workspace.join(&prompt.path);
    let text = std::fs::read_to_string(&full).map_err(|e| disk::io(&full, &e))?;
    let claims = match claims_path {
        Some(path) => read_claims(path)?,
        None => Vec::new(),
    };
    let landing = prepare(
        workspace,
        &store,
        &sources,
        prompt,
        &text,
        &claims,
        Carry::Unnamed,
    )?;
    let unchanged = match &landing.base {
        Some(base) => restamped(&store, base, &landing.prompt_path)? == landing.state,
        None => false,
    };
    if unchanged {
        return Err(error(
            OutcomeCode::InvalidCandidate,
            format!(
                "module {:?} matches its committed state: the prompt, its claims and every covered file are as the last landing recorded them, so there is nothing to record",
                landing.module
            ),
        ));
    }
    let mut payload = json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "kind": landing.kind.as_str(),
        "module": landing.module,
        "outcome": if check { "would-stage" } else { "staged" },
        "promptPath": landing.prompt_path,
        "target": landing.kind.as_str(),
    });
    merge(&mut payload, &landing.report);
    if check {
        payload["checked"] = json!(true);
        payload["staged"] = json!(false);
        return Ok(payload);
    }
    for record in staged_records(workspace)? {
        if record.module == landing.module {
            sweep_record(workspace, &record.path)?;
        }
    }
    let dir = record_dir(workspace, &landing.module, &landing.state);
    write_file(&dir.join(crate::staging::DOCS_PROMPT_FILE), text.as_bytes())?;
    let mut listed: Vec<Value> = Vec::new();
    for object in &landing.objects {
        write_file(&dir.join("objects").join(&object.name), &object.payload)?;
        listed.push(json!({"kind": object.kind.as_wire(), "name": object.name}));
    }
    let record = json!({
        "baseStateKey": landing.base,
        "kind": LANDING_RECORD,
        "module": landing.module,
        "newState": landing.state,
        "objects": listed,
        "prompt": landing.prompt,
        "promptPath": landing.prompt_path,
        "receiptVersion": crate::receipt::RECEIPT_VERSION,
        "report": landing.report,
        "target": landing.kind.as_str(),
        "transition": landing.transition,
    });
    write_file(&dir.join("record.json"), &canonical_bytes(&record))?;
    payload["record"] = json!(display_path(workspace, &dir));
    Ok(payload)
}

fn merge(payload: &mut Value, extra: &Value) {
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key.as_str()] = value.clone();
    }
}

fn read_claims(path: &Path) -> Result<Vec<Value>> {
    let bytes = std::fs::read(path).map_err(|e| disk::io(path, &e))?;
    let refuse = |why: String| {
        error_with(
            OutcomeCode::InvalidCandidate,
            format!(
                "the --attribution file of an anchored module is a JSON array of claims: {why}"
            ),
            json!({"claimContract": claim_contract()}),
        )
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|err| refuse(err.to_string()))?;
    let listed = value.get("claims").unwrap_or(&value);
    listed
        .as_array()
        .cloned()
        .ok_or_else(|| refuse("it holds no array".into()))
}

/// `napl commit` for one staged anchored or spec record.
pub fn commit_record(workspace: &Path, record: &Path) -> CommitReport {
    match run_commit_record(workspace, record) {
        Ok(payload) => CommitReport {
            outcome: OutcomeCode::Success,
            payload,
        },
        Err(err) => CommitReport {
            outcome: err.code,
            payload: error_payload(&err, false, false),
        },
    }
}

fn run_commit_record(workspace: &Path, record: &Path) -> Result<Value> {
    let store = disk::init(workspace)?;
    recover(&store)?;
    let landing = read_record(&record_directory(record)?)?;
    let publication = disk::hold_publication(&store)?;
    let landed = install(workspace, &store, &landing, false)?;
    drop(publication);
    let mut payload = json!({
        "attribution": "fresh",
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "head": landed.head,
        "installed": [],
        "kind": landing.kind.as_str(),
        "module": landing.module,
        "outcome": "success",
        "prompt": landing.prompt,
        "promptPath": landing.prompt_path,
        "provenancePublished": true,
        "semanticStatePublished": true,
        "target": landing.kind.as_str(),
        "transition": landed.transition,
    });
    merge(&mut payload, &landing.report);
    crate::porcelain::repack_if_loose(&store)?.record(&mut payload);
    crate::interop::agents_block::refresh_after_landing(workspace, &mut payload);
    Ok(payload)
}

fn read_record(dir: &Path) -> Result<Prepared> {
    let meta = record_meta(dir)?;
    let module = meta["module"].as_str().unwrap_or_default().to_string();
    let damaged = |what: &str| {
        error(
            OutcomeCode::InvalidReceipt,
            format!("the staged record of module {module:?} has no readable {what}; re-run `napl add --module {module}`"),
        )
    };
    let field = |name: &str| {
        meta[name]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| damaged(name))
    };
    let kind = meta["target"]
        .as_str()
        .and_then(ModuleKind::from_name)
        .filter(|kind| *kind != ModuleKind::Generated)
        .ok_or_else(|| damaged("kind"))?;
    let mut objects: Vec<PendingObject> = Vec::new();
    for listed in meta["objects"]
        .as_array()
        .ok_or_else(|| damaged("objects"))?
    {
        let name = listed["name"].as_str().ok_or_else(|| damaged("objects"))?;
        let object_kind = listed["kind"]
            .as_str()
            .and_then(ObjectKind::from_wire)
            .ok_or_else(|| damaged("objects"))?;
        if !crate::canon::is_object_name(name) {
            return Err(damaged("objects"));
        }
        let path = dir.join("objects").join(name);
        let object = pending_bytes(
            object_kind,
            std::fs::read(&path).map_err(|e| disk::io(&path, &e))?,
        );
        if object.name != name {
            return Err(damaged("objects"));
        }
        if object_kind == ObjectKind::Transition {
            let body: Value = serde_json::from_slice(&object.payload).unwrap_or_default();
            if body["contractVersion"] != json!(crate::version::CONTRACT_VERSION) {
                return Err(damaged("transition of this store contract"));
            }
        }
        objects.push(object);
    }
    Ok(Prepared {
        kind,
        prompt_path: field("promptPath")?,
        prompt: field("prompt")?,
        base: meta["baseStateKey"].as_str().map(str::to_string),
        state: field("newState")?,
        transition: field("transition")?,
        objects,
        report: meta["report"].clone(),
        module,
    })
}

/// End an anchored or spec module's tenancy, or answer `None` when it holds
/// none. Its code and its prompt are the user's, so no file is touched.
pub fn end_tenancy(workspace: &Path, store: &Store, module: &str) -> Result<Option<Value>> {
    let states = head_states(store, store.head()?.as_deref())?;
    let held = [ModuleKind::Anchored, ModuleKind::Spec]
        .into_iter()
        .find_map(|kind| {
            Some((
                kind,
                states
                    .get(&(kind.as_str().to_string(), module.to_string()))?
                    .clone(),
            ))
        });
    let Some((kind, state_key)) = held else {
        return Ok(None);
    };
    let transition = Transition {
        module: module.to_string(),
        target: kind.as_str().to_string(),
        input_key: String::new(),
        base_state_key: state_key.clone(),
        new_state: String::new(),
        receipt: String::new(),
        surface: String::new(),
        footprint: Footprint {
            read_set: vec![format!("base-state:{state_key}")],
            write_set: vec![state_write_key(kind.as_str(), module)],
            derived_projections: Vec::new(),
            install_paths: Vec::new(),
        },
        kind: Some(crate::remove::MODULE_REMOVED.to_string()),
        prompt: None,
    };
    let object = pending(ObjectKind::Transition, &transition_json(&transition));
    let publication = disk::hold_publication(store)?;
    disk::publish(store, object.kind, &object.payload, &object.name)?;
    let head = under_locks(store, kind.as_str(), module, || {
        swap(
            workspace,
            store,
            kind,
            module,
            Some(&state_key),
            None,
            &object.name,
            Vec::new(),
        )
    })?;
    drop(publication);
    let mut payload = json!({
        "blobsPublished": true,
        "contractVersion": crate::version::CONTRACT_VERSION,
        "head": head,
        "installed": [],
        "kind": crate::remove::MODULE_REMOVED,
        "module": module,
        "outcome": "success",
        "provenancePublished": true,
        "semanticStatePublished": true,
        "target": kind.as_str(),
        "transition": object.name,
    });
    crate::porcelain::repack_if_loose(store)?.record(&mut payload);
    Ok(Some(payload))
}

/// Why an anchored or spec module needs a landing, in the pending vocabulary.
fn pending_reason(
    workspace: &Path,
    source: &SourceModule,
    recorded: Option<&Recorded>,
) -> Option<&'static str> {
    let Some(recorded) = recorded else {
        return Some(NEVER_COMMITTED);
    };
    let written = std::fs::read(workspace.join(&source.path)).unwrap_or_default();
    (object_name(ObjectKind::Blob, &written) != recorded.prompt).then_some(SOURCE_CHANGED)
}

/// The anchored and spec modules as `napl status` lists them: one row per
/// committed module, and the names that need a landing.
pub fn status_rows(
    workspace: &Path,
    store: &Store,
    sources: &[SourceModule],
    states: &States,
) -> Result<(Vec<Value>, Vec<String>)> {
    let mut rows: Vec<Value> = Vec::new();
    let mut waiting: Vec<String> = Vec::new();
    for source in sources
        .iter()
        .filter(|source| source.kind != ModuleKind::Generated)
    {
        if !workspace.join(&source.path).is_file() {
            continue;
        }
        let recorded = recorded(store, states, source.kind, &source.module)?;
        let reason = pending_reason(workspace, source, recorded.as_ref());
        if reason.is_some() {
            waiting.push(source.module.clone());
        }
        if let Some(recorded) = recorded {
            let mut row = json!({"baseStateKey": recorded.state_key, "module": source.module});
            merge(&mut row, &state_facts(source, Some(&recorded), reason));
            rows.push(row);
        }
    }
    Ok((rows, waiting))
}

/// The anchored and spec modules waiting for a landing, as the empty-commit
/// teacher names them: each beside the `napl add` that stages it.
pub fn awaiting_landing(workspace: &Path, store: &Store, states: &States) -> Result<Vec<Value>> {
    let mut out: Vec<Value> = Vec::new();
    for source in discover_sources(workspace)? {
        if source.kind == ModuleKind::Generated {
            continue;
        }
        let recorded = recorded(store, states, source.kind, &source.module)?;
        if recorded.is_some() && pending_reason(workspace, &source, recorded.as_ref()).is_some() {
            out.push(json!({
                "addCommand": format!("napl add --module {}", source.module),
                "driftedPaths": [source.path],
                "module": source.module,
                "target": source.kind.as_str(),
            }));
        }
    }
    Ok(out)
}

fn state_facts(
    source: &SourceModule,
    recorded: Option<&Recorded>,
    reason: Option<&'static str>,
) -> Value {
    let mut facts = json!({
        "kind": source.kind.as_str(),
        "pending": reason.is_some(),
        "pendingReason": reason,
        "pendingReasons": reason.into_iter().collect::<Vec<&str>>(),
    });
    if source.kind == ModuleKind::Anchored {
        facts["claims"] = json!(recorded.map_or(0, |recorded| recorded.claims.len()) as u64);
        facts["coveredFiles"] =
            json!(recorded.map_or(0, |recorded| recorded.coverage.len()) as u64);
        facts["covers"] = json!(source.covers);
    }
    if !source.satisfies.is_empty() {
        facts["satisfies"] = json!(source.satisfies);
    }
    facts
}

/// `napl status --module <m>` for an anchored or spec module: what it covers,
/// each sentence with the code that answers to it now, and what drifted.
pub fn plan(workspace: &Path, source: &SourceModule) -> Result<Value> {
    let store = disk::open(workspace);
    let states = head_states(&store, store.head()?.as_deref())?;
    let recorded = recorded(&store, &states, source.kind, &source.module)?;
    let full = workspace.join(&source.path);
    let text = std::fs::read_to_string(&full).map_err(|e| disk::io(&full, &e))?;
    let current = covered_files(workspace, &source.covers)?;
    let observed = match &recorded {
        Some(recorded) => Some(observe(&store, &source.path, &text, &current, recorded)?),
        None => None,
    };
    let sentences: Vec<Value> = statements(&source.path, &text)?
        .iter()
        .map(|statement| {
            let claims: Vec<Value> = observed
                .iter()
                .flat_map(Observed::live)
                .filter(|(claimed, _)| claimed.reference == statement.reference)
                .map(|(_, place)| json!({"lines": lines_json(place.lines), "path": place.path}))
                .collect();
            let mut row = json!({
                "id": statement.id,
                "lines": statement.lines,
                "sentence": format!("{}#{}", source.module, statement.reference),
                "text": statement.text,
            });
            if source.kind == ModuleKind::Anchored {
                row["claims"] = Value::Array(claims);
            }
            row
        })
        .collect();
    let mut plan = json!({"promptPath": source.path, "sentences": sentences});
    if source.kind == ModuleKind::Anchored {
        plan["claimContract"] = claim_contract();
        plan["coveredFiles"] = json!(current.keys().collect::<Vec<&String>>());
        plan["covers"] = json!(source.covers);
    }
    let reason = pending_reason(workspace, source, recorded.as_ref());
    let mut state = json!({"tracked": recorded.is_some()});
    merge(&mut state, &state_facts(source, recorded.as_ref(), reason));
    let findings: Vec<Value> = crate::drift::report(workspace)?["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["module"].as_str() == Some(&source.module))
        .cloned()
        .collect();
    if !findings.is_empty() {
        state["driftFindings"] = Value::Array(findings);
    }
    Ok(json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "kind": source.kind.as_str(),
        "module": source.module,
        "plan": plan,
        "state": state,
    }))
}

/// The bytes of a covered file as a snapshot's landing saw them, or `None` when no
/// anchored module covered it then or the file has moved on.
///
/// The store holds no covered bytes, so the working tree serves them exactly while
/// its content hash is still the recorded one.
pub fn covered_bytes(workspace: &Path, store: &Store, head: &str, path: &str) -> Option<Vec<u8>> {
    let states = head_states(store, Some(head)).ok()?;
    let bytes = std::fs::read(workspace.join(path)).ok()?;
    let hash = file_hash_hex(&bytes);
    states
        .keys()
        .filter(|(under, _)| under == ModuleKind::Anchored.as_str())
        .filter_map(|(_, module)| {
            recorded(store, &states, ModuleKind::Anchored, module)
                .ok()
                .flatten()
        })
        .any(|recorded| {
            recorded
                .coverage
                .get(path)
                .is_some_and(|(seen, _)| *seen == hash)
        })
        .then_some(bytes)
}

/// Which sentences answer for a covered file's lines as they stand now, or `None`
/// when no committed anchored module covers the path.
pub fn blame(workspace: &Path, store: &Store, path: &str) -> Result<Option<Value>> {
    let states = head_states(store, store.head()?.as_deref())?;
    let mut claims: Vec<(Tracked, Value)> = Vec::new();
    let mut modules: Vec<String> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut unexplained: BTreeSet<Option<(u32, u32)>> = BTreeSet::new();
    let mut deleted: BTreeSet<Gap> = BTreeSet::new();
    for source in discover_sources(workspace)? {
        if source.kind != ModuleKind::Anchored {
            continue;
        }
        let Some(recorded) = recorded(store, &states, source.kind, &source.module)? else {
            continue;
        };
        let current = covered_files(workspace, &source.covers)?;
        let Some(covered) = current.get(path) else {
            continue;
        };
        let Some(text) = read_listed(&workspace.join(&source.path))? else {
            continue;
        };
        bytes.clone_from(covered);
        modules.push(source.module.clone());
        let observed = observe(store, &source.path, &text, &current, &recorded)?;
        unexplained.extend(observed.unexplained.get(path).into_iter().flatten());
        deleted.extend(observed.deleted.get(path).into_iter().flatten());
        for (statement, place) in observed.live().filter(|(_, place)| place.path == path) {
            claims.push((
                place.clone(),
                json!({
                    "lines": lines_json(place.lines),
                    "module": source.module,
                    "promptLines": statement.lines,
                    "promptPath": source.path,
                    "sentence": format!("{}#{}", source.module, statement.reference),
                    "text": statement.text,
                }),
            ));
        }
    }
    if modules.is_empty() {
        return Ok(None);
    }
    claims.sort_by_key(|(place, _)| place.lines);
    let mut blamed =
        crate::blame::covered_json(path, &modules, &String::from_utf8_lossy(&bytes), &claims);
    if !unexplained.is_empty() || !deleted.is_empty() {
        blamed["unexplained"] =
            unexplained::rows(&Vec::from_iter(unexplained), &Vec::from_iter(deleted)).into();
    }
    Ok(Some(blamed))
}

/// The covers warnings `napl lint` reports: a glob that matches nothing, and two
/// modules covering the same file.
pub fn covers_findings(
    workspace: &Path,
    sources: &[SourceModule],
) -> Result<Vec<crate::lint::Finding>> {
    let mut out: Vec<crate::lint::Finding> = Vec::new();
    let mut covering: Vec<(&str, BTreeSet<String>)> = Vec::new();
    for source in sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Anchored)
    {
        let mut files: BTreeSet<String> = BTreeSet::new();
        for glob in &source.covers {
            let matched = covered_files(workspace, std::slice::from_ref(glob))?;
            if matched.is_empty() {
                out.push(crate::lint::Finding::CoversNothing {
                    module: source.module.clone(),
                    glob: glob.clone(),
                });
            }
            files.extend(matched.into_keys());
        }
        for (other, theirs) in &covering {
            let shared: Vec<String> = files.intersection(theirs).cloned().collect();
            if !shared.is_empty() {
                out.push(crate::lint::Finding::OverlappingCovers {
                    module: (*other).to_string(),
                    with: source.module.clone(),
                    paths: shared,
                });
            }
        }
        covering.push((&source.module, files));
    }
    Ok(out)
}

/// `napl init --seed <dir>`: initialize the workspace when there is none, then
/// write a starter anchored prompt covering the directory.
///
/// `rest` is the invocation without the seed flag, so whatever else init learns
/// to do still happens. The prompt claims nothing and never replaces a file.
pub fn run_seed(cwd: &Path, seed: &str, args: &[String]) -> Result<CliResult> {
    let mut rest: Vec<String> = Vec::new();
    let mut given = args.iter();
    while let Some(arg) = given.next() {
        if arg == "--seed" {
            given.next();
        } else if !arg.starts_with("--seed=") {
            rest.push(arg.clone());
        }
    }
    let workspace = find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let planned = plan_seed(&workspace, cwd, seed)?;
    let initialized = crate::init::run_init(cwd, &rest)?;
    if initialized.exit_code != 0 {
        return Ok(initialized);
    }
    let mut payload: Value =
        crate::canon::parse_json(&initialized.stdout, "napl init", OutcomeCode::IoError)?;
    write_file(&workspace.join(&planned.path), planned.text.as_bytes())?;
    payload["seed"] = json!({
        "coveredFiles": covered_files(&workspace, std::slice::from_ref(&planned.glob))?.len() as u64,
        "covers": [planned.glob],
        "module": planned.module,
        "nextSteps": [
            format!("write one sentence per behaviour in {}", planned.path),
            format!("napl status --module {} lists each sentence with the id a claim names", planned.module),
            format!("napl add --module {} --attribution <claims.json> stages the claims, and napl commit records them", planned.module),
        ],
        "path": planned.path,
    });
    Ok(CliResult {
        stdout: canonical_bytes(&payload),
        exit_code: 0,
    })
}

struct Seed {
    module: String,
    path: String,
    glob: String,
    text: String,
}

fn plan_seed(workspace: &Path, cwd: &Path, seed: &str) -> Result<Seed> {
    let refuse = |why: String| Err(crate::cli::usage(&why));
    let full = cwd.join(seed);
    let (Ok(full), Ok(root)) = (full.canonicalize(), workspace.canonicalize()) else {
        return refuse(format!(
            "--seed names a directory to cover, and {seed:?} is not one"
        ));
    };
    let Ok(relative) = full.strip_prefix(&root) else {
        return refuse(format!(
            "--seed names a directory inside the workspace, and {seed:?} is outside it"
        ));
    };
    if !full.is_dir() {
        return refuse(format!(
            "--seed names a directory to cover, and {seed:?} is a file"
        ));
    }
    let dir = relative.to_string_lossy().replace('\\', "/");
    if !dir.is_empty() {
        crate::paths::check_canonical_path(&dir, OutcomeCode::Usage)?;
    }
    let named = if dir.is_empty() { &full } else { relative };
    let base = named
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "workspace".to_string());
    let taken: BTreeSet<String> = discover_sources(workspace)?
        .into_iter()
        .map(|source| source.module)
        .collect();
    let module = if taken.contains(&base) {
        dir.replace('/', "-")
    } else {
        base.clone()
    };
    let path = crate::paths::join_root(
        &dir,
        &format!("{}.{SOURCE_EXTENSION}", crate::paths::encode_name(&base)),
    );
    if module.is_empty() || taken.contains(&module) {
        return refuse(format!(
            "a module named {base:?} already exists, so --seed {seed} has no name to give"
        ));
    }
    if workspace.join(&path).exists() {
        return refuse(format!(
            "{path} already exists, and --seed never writes over a prompt"
        ));
    }
    let glob = crate::paths::join_root(&dir, "**");
    let text = format!(
        "---\nmodule: \"{module}\"\nkind: anchored\ncovers: [\"{glob}\"]\n---\n# {module}\n\n:::docs\nThis prompt describes the code under `{}`. Write one sentence per behaviour below, in plain English, then claim the\nlines that implement each one.\n:::\n",
        if dir.is_empty() { "." } else { &dir }
    );
    parse_source(&path, &text)?;
    Ok(Seed {
        module,
        path,
        glob,
        text,
    })
}
