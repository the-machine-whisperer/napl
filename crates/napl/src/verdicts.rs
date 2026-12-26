use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use napl_store::hash::content_hash;
use napl_store::store_hash::ObjectKind;
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use serde_json::{json, Value};

use crate::amend::outline;
use crate::attribution;
use crate::canon::{canonical_bytes, is_object_name};
use crate::compile::head_states;
use crate::disk::{self, Store};
use crate::error::{error, OutcomeCode, Result};
use crate::kinds::{self, ModuleKind, Statement};
use crate::objects::{read_module_state, ModuleState};
use crate::reanchor::{file_hash_hex, follow, Tracked};
use crate::source::SourceModule;
use crate::store_view::{flatten_tree, get_blob, get_json, get_object, has_object, ObjectSource};
use crate::workspace::{covered_files, discover_sources};

pub const CONSISTENT: &str = "consistent";
pub const VERDICTS: [&str; 4] = [CONSISTENT, "code-deviates", "spec-outdated", "unclear"];
pub const DIRECTIONS: [&str; 3] = ["update-spec", "update-code", "accept-divergence"];
pub const VERDICT_DIR: &str = "verdicts";
pub const ANSWER_DIR: &str = "questions";
const LOCK: &str = "verdicts";
const OWNER: &str = "verdict";
const KEY_CHARS: usize = 32;

type States = BTreeMap<(String, String), String>;
type Places = BTreeMap<String, BTreeSet<(String, Option<(u32, u32)>)>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    pub path: String,
    pub first: u32,
    pub last: u32,
    pub text: String,
    hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub sentence: String,
    pub module: String,
    pub text: String,
    pub spec_hash: String,
    pub code: Vec<Range>,
}

impl Judged {
    pub fn fingerprint(&self) -> String {
        let mut hashes: Vec<&str> = self.code.iter().map(|range| range.hash.as_str()).collect();
        hashes.sort_unstable();
        content_hash(&hashes.join("\n"))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Standing {
    pub judged: Judged,
    pub verdict: String,
    pub judge: Value,
    pub evidence: String,
    pub object: String,
    pub direction: Option<String>,
}

impl Standing {
    pub fn is_awaiting(&self) -> bool {
        self.verdict != CONSISTENT && self.direction.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fresh {
    pub sentence: String,
    pub verdict: String,
    pub spec_hash: String,
    pub code_fingerprint: String,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Latest {
    object: String,
    verdict: Value,
    detail: Value,
    direction: Option<String>,
}

pub fn sentences(workspace: &Path, only: Option<&BTreeSet<String>>) -> Result<Vec<Judged>> {
    let store = disk::open(workspace);
    let states = head_states(&store, store.head()?.as_deref())?;
    let mut out = Vec::new();
    for source in discover_sources(workspace)? {
        if only.is_some_and(|only| !only.contains(&source.module)) {
            continue;
        }
        let full = workspace.join(&source.path);
        let text = std::fs::read_to_string(&full).map_err(|err| disk::io(&full, &err))?;
        let statements = kinds::statements(&source.path, &text)?;
        let mut places = match source.kind {
            ModuleKind::Anchored => anchored_places(workspace, &store, &states, &source, &text)?,
            ModuleKind::Generated => {
                generated_places(workspace, &store, &states, &source, &statements)?
            }
            ModuleKind::Spec => Places::new(),
        };
        let shape = outline(&text);
        for statement in statements {
            let Some(sentence) = shape.sentences.iter().find(|one| one.id == statement.id) else {
                continue;
            };
            let code = places.remove(&statement.reference).unwrap_or_default();
            out.push(Judged {
                sentence: format!("{}#{}", source.module, statement.reference),
                module: source.module.clone(),
                text: statement.text.trim().to_string(),
                spec_hash: sentence.hash.clone(),
                code: ranges(workspace, code),
            });
        }
    }
    Ok(out)
}

fn anchored_places(
    workspace: &Path,
    store: &Store,
    states: &States,
    source: &SourceModule,
    text: &str,
) -> Result<Places> {
    let Some(recorded) = kinds::recorded(store, states, source.kind, &source.module)? else {
        return Ok(Places::new());
    };
    let current = covered_files(workspace, &source.covers)?;
    let observed = kinds::observe(store, &source.path, text, &current, &recorded)?;
    let mut out = Places::new();
    for (statement, place) in observed.live() {
        out.entry(statement.reference.clone())
            .or_default()
            .insert((place.path.clone(), place.lines));
    }
    Ok(out)
}

fn generated_places(
    workspace: &Path,
    store: &Store,
    states: &States,
    source: &SourceModule,
    current: &[Statement],
) -> Result<Places> {
    let spoken: BTreeSet<&str> = current.iter().map(|one| one.reference.as_str()).collect();
    let mut out = Places::new();
    for target in &source.targets {
        let Some(name) = states.get(&(target.clone(), source.module.clone())) else {
            continue;
        };
        let state = read_module_state(store, name)?;
        attributed(workspace, store, source, &state, &spoken, &mut out)?;
    }
    Ok(out)
}

fn attributed(
    workspace: &Path,
    store: &Store,
    source: &SourceModule,
    state: &ModuleState,
    spoken: &BTreeSet<&str>,
    out: &mut Places,
) -> Result<()> {
    let (Some(recorded), Some(prompt)) = (&state.attribution, &state.prompt) else {
        return Ok(());
    };
    let held = [&recorded.record, prompt, &state.output_tree];
    if !held.iter().all(|name| has_object(store, name)) {
        return Ok(());
    }
    let bytes = get_blob(store, &recorded.record)?;
    let Some(record) = attribution::parse(&String::from_utf8_lossy(&bytes)) else {
        return Ok(());
    };
    let committed = crate::staging::committed_prompt(store, prompt, &source.module)?;
    let statements = kinds::statements(&source.path, &committed)?;
    let owned = flatten_tree(store, &state.output_tree)?;
    let mut claims: Vec<(Vec<String>, Tracked)> = Vec::new();
    for entry in record.entries {
        let Some(path) = entry.file.clone().filter(|path| owned.contains_key(path)) else {
            continue;
        };
        let answered: Vec<String> = statements
            .iter()
            .filter(|one| {
                entry.whole_prompt
                    || (one.body_lines.0 <= entry.prompt_end
                        && entry.prompt_start <= one.body_lines.1)
            })
            .filter(|one| spoken.contains(one.reference.as_str()))
            .map(|one| one.reference.clone())
            .collect();
        if answered.is_empty() {
            continue;
        }
        let lines = (!entry.whole_file).then_some((entry.line_start, entry.line_end));
        claims.push((answered, Tracked { path, lines }));
    }
    let mut hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (_, claim) in &claims {
        if hashes.contains_key(&claim.path) {
            continue;
        }
        let committed = get_blob(store, &owned[&claim.path].0)?;
        hashes.insert(claim.path.clone(), file_hash_hex(&committed));
        if let Ok(bytes) = std::fs::read(workspace.join(&claim.path)) {
            files.insert(claim.path.clone(), bytes);
        }
    }
    let tracked: Vec<Tracked> = claims.iter().map(|(_, claim)| claim.clone()).collect();
    let load = |path: &str| {
        Ok(LineMap::from_bytes(
            &get_blob(store, &owned[path].0)?,
            Syntax::of_path(path),
        ))
    };
    let followed = follow(&hashes, &load, &files, &tracked)?;
    for ((answered, _), place) in claims.iter().zip(followed.placed) {
        let Some(place) = place else {
            continue;
        };
        for reference in answered {
            out.entry(reference.clone())
                .or_default()
                .insert((place.path.clone(), place.lines));
        }
    }
    Ok(())
}

fn ranges(workspace: &Path, places: BTreeSet<(String, Option<(u32, u32)>)>) -> Vec<Range> {
    places
        .into_iter()
        .filter_map(|(path, lines)| {
            let bytes = std::fs::read(workspace.join(&path)).ok()?;
            let all: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
            let (first, last) = lines.unwrap_or((1, all.len().max(1) as u32));
            let slice: Vec<u8> = all
                .iter()
                .skip(first.saturating_sub(1) as usize)
                .take((last + 1).saturating_sub(first) as usize)
                .flat_map(|line| line.iter().copied())
                .collect();
            Some(Range {
                path,
                first,
                last,
                text: String::from_utf8_lossy(&slice).into_owned(),
                hash: file_hash_hex(&slice),
            })
        })
        .collect()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    files.sort();
    files
}

fn names_of(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .filter(|word| is_object_name(word))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn roots(store: &Store) -> Vec<String> {
    [VERDICT_DIR, ANSWER_DIR]
        .iter()
        .flat_map(|dir| files(&store.root.join(dir)))
        .flat_map(|path| names_of(&path))
        .collect()
}

fn latest(store: &Store, names: &[String]) -> Option<Latest> {
    let kinds: Vec<(&String, ObjectKind)> = names
        .iter()
        .filter_map(|name| Some((name, get_object(store, name).ok()?.0)))
        .collect();
    let (object, _) = kinds
        .iter()
        .rev()
        .find(|(_, kind)| *kind == ObjectKind::Verdict)?;
    let verdict = get_json(store, object, ObjectKind::Verdict).ok()?;
    let detail = verdict["detail"]
        .as_str()
        .and_then(|name| get_json(store, name, ObjectKind::VerdictDetail).ok())
        .unwrap_or(Value::Null);
    let direction = kinds
        .iter()
        .rev()
        .filter(|(_, kind)| *kind == ObjectKind::Decision)
        .filter_map(|(name, _)| get_json(store, name, ObjectKind::Decision).ok())
        .filter(|decision| decision["subject"]["id"].as_str() == Some(object.as_str()))
        .find_map(|decision| {
            decision["outcome"]
                .as_str()
                .filter(|outcome| DIRECTIONS.contains(outcome))
                .map(str::to_string)
        });
    Some(Latest {
        object: (*object).clone(),
        verdict,
        detail,
        direction,
    })
}

pub fn standing(workspace: &Path) -> Result<Vec<Standing>> {
    Ok(current(workspace)?
        .into_iter()
        .filter_map(|(judged, one)| {
            let fingerprint = judged.fingerprint();
            let holds = one.detail["codeFingerprint"].as_str() == Some(&fingerprint);
            holds.then(|| Standing {
                judged,
                verdict: one.verdict["verdict"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                judge: one.verdict["judge"].clone(),
                evidence: one.detail["evidence"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                object: one.object,
                direction: one.direction,
            })
        })
        .collect())
}

/// The latest verdict on each sentence whose spec hash is still the sentence's,
/// whatever its code side says, sorted by sentence.
fn current(workspace: &Path) -> Result<Vec<(Judged, Latest)>> {
    let store = disk::open(workspace);
    let recorded: Vec<Latest> = files(&store.root.join(VERDICT_DIR))
        .iter()
        .filter_map(|path| latest(&store, &names_of(path)))
        .collect();
    let modules: BTreeSet<String> = recorded
        .iter()
        .filter_map(|one| one.verdict["sentence"].as_str()?.split_once('#'))
        .map(|(module, _)| module.to_string())
        .collect();
    if modules.is_empty() {
        return Ok(Vec::new());
    }
    let now: BTreeMap<String, Judged> = sentences(workspace, Some(&modules))?
        .into_iter()
        .map(|judged| (judged.sentence.clone(), judged))
        .collect();
    let mut out: Vec<(Judged, Latest)> = recorded
        .into_iter()
        .filter_map(|one| {
            let judged = now.get(one.verdict["sentence"].as_str()?)?;
            (one.verdict["specHash"].as_str() == Some(&judged.spec_hash))
                .then(|| (judged.clone(), one))
        })
        .collect();
    out.sort_by(|left, right| left.0.sentence.cmp(&right.0.sentence));
    Ok(out)
}

/// What [`awaiting_direction`] lists where the code side cannot be read, as on a
/// hosted copy: every undirected, disagreeing verdict whose sentence has not
/// moved, each naming under `promised` the detail that would have to judge it.
pub fn awaiting_on_spec(workspace: &Path) -> Result<Vec<Value>> {
    Ok(current(workspace)?
        .into_iter()
        .filter(|(_, one)| {
            one.direction.is_none() && one.verdict["verdict"].as_str() != Some(CONSISTENT)
        })
        .map(|(judged, one)| {
            json!({
                "sentence": judged.sentence,
                "verdict": one.verdict["verdict"],
                "module": judged.module,
                "judge": one.verdict["judge"],
                "promised": one.verdict["detail"],
            })
        })
        .collect())
}

pub fn awaiting_direction(workspace: &Path) -> Result<Vec<Value>> {
    Ok(standing(workspace)?
        .iter()
        .filter(|one| one.is_awaiting())
        .map(|one| {
            json!({
                "sentence": one.judged.sentence,
                "verdict": one.verdict,
                "module": one.judged.module,
                "judge": one.judge,
            })
        })
        .collect())
}

fn under_lock<T>(store: &Store, act: impl FnOnce() -> Result<T>) -> Result<T> {
    let publication = disk::hold_publication(store)?;
    let guard = disk::take_lock(store, LOCK)?;
    let done = act();
    disk::release_lock(guard)?;
    drop(publication);
    let done = done?;
    crate::porcelain::repack_if_loose(store)?;
    Ok(done)
}

fn keep(store: &Store, path: &Path, names: &[String]) -> Result<()> {
    let text: String = names.iter().map(|name| format!("{name}\n")).collect();
    napl_store::store_io::replace_file(&store.root, path, "record", text.as_bytes())
        .map_err(crate::maintenance::pack_store_error)
}

fn publish(store: &Store, kind: ObjectKind, value: &Value) -> Result<String> {
    disk::publish(store, kind, &canonical_bytes(value), OWNER)
}

fn sentence_path(store: &Store, sentence: &str) -> PathBuf {
    store
        .root
        .join(VERDICT_DIR)
        .join(&content_hash(sentence)[..KEY_CHARS])
}

fn file_one(store: &Store, bundle: &str, judge: &Value, one: &Fresh) -> Result<()> {
    let path = sentence_path(store, &one.sentence);
    let mut names = names_of(&path);
    let decided = latest(store, &names).is_some_and(|latest| {
        latest.direction.is_some()
            && latest.verdict["verdict"].as_str() == Some(&one.verdict)
            && latest.verdict["specHash"].as_str() == Some(&one.spec_hash)
            && latest.detail["codeFingerprint"].as_str() == Some(&one.code_fingerprint)
    });
    if decided {
        return Ok(());
    }
    let detail = publish(
        store,
        ObjectKind::VerdictDetail,
        &json!({"bundleHash": bundle, "evidence": one.evidence, "codeFingerprint": one.code_fingerprint}),
    )?;
    let verdict = publish(
        store,
        ObjectKind::Verdict,
        &json!({
            "v": 1,
            "sentence": one.sentence,
            "verdict": one.verdict,
            "judge": judge,
            "specHash": one.spec_hash,
            "detail": detail,
        }),
    )?;
    names.retain(|name| *name != detail && *name != verdict);
    names.extend([detail, verdict]);
    keep(store, &path, &names)
}

pub fn record(workspace: &Path, bundle: &str, judge: &Value, fresh: &[Fresh]) -> Result<()> {
    let store = disk::init(workspace)?;
    under_lock(&store, || {
        fresh
            .iter()
            .try_for_each(|one| file_one(&store, bundle, judge, one))
    })
}

pub fn direct(workspace: &Path, sentence: &str, object: &str, decision: &Value) -> Result<String> {
    let store = disk::init(workspace)?;
    under_lock(&store, || {
        let path = sentence_path(&store, sentence);
        let mut names = names_of(&path);
        if latest(&store, &names).is_none_or(|latest| latest.object != object) {
            return Err(error(
                OutcomeCode::WriteConflict,
                format!("the verdict on {sentence} was replaced while you were reading it"),
            ));
        }
        let name = publish(&store, ObjectKind::Decision, decision)?;
        names.push(name.clone());
        keep(&store, &path, &names)?;
        Ok(name)
    })
}

pub fn answer(workspace: &Path, question: &str) -> Option<String> {
    names_of(&disk::open(workspace).root.join(ANSWER_DIR).join(question))
        .into_iter()
        .next()
}

pub fn record_answer(workspace: &Path, question: &str, decision: &Value) -> Result<String> {
    let store = disk::init(workspace)?;
    under_lock(&store, || {
        let path = store.root.join(ANSWER_DIR).join(question);
        if let Some(name) = names_of(&path).into_iter().next() {
            return Ok(name);
        }
        let name = publish(&store, ObjectKind::Decision, decision)?;
        keep(&store, &path, std::slice::from_ref(&name))?;
        Ok(name)
    })
}
