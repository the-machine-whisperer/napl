use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path};

use napl_store::store_linemap::align::Alignment;
use napl_store::store_linemap::anchor::{reanchor, Answer, Claim, Spot};
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
use napl_store::store_linemap::object;
use serde_json::{json, Value};

use crate::cli::CliResult;
use crate::cli::CommandSpec;
use crate::error::Result;

/// `napl reanchor` reads one JSON request on stdin and answers with one JSON
/// line: the claims placed at their new lines, and the changed lines no claim
/// covers.
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "reanchor",
        example: "napl reanchor < request.json",
        summary: "move claims to their new lines by line fingerprint, with no git process",
        usage: "napl reanchor < request",
        flags: &[],
        passthrough: false,
        run: run_reanchor,
    }]
}

const EXIT_REFUSED: i32 = 2;

fn refuse(message: &str) -> CliResult {
    let mut stdout = serde_json::to_vec(&json!({"error": message})).unwrap_or_default();
    stdout.push(b'\n');
    CliResult {
        stdout,
        exit_code: EXIT_REFUSED,
    }
}

fn reply(value: &Value) -> CliResult {
    let mut stdout = serde_json::to_vec(value).unwrap_or_default();
    stdout.push(b'\n');
    CliResult {
        stdout,
        exit_code: 0,
    }
}

pub(crate) fn run_reanchor(_cwd: &Path, _args: &[String]) -> Result<CliResult> {
    let mut input = Vec::new();
    if std::io::stdin().read_to_end(&mut input).is_err() {
        return Ok(refuse("could not read stdin"));
    }
    Ok(match serve(&input) {
        Ok(value) => reply(&value),
        Err(message) => refuse(&message),
    })
}

fn serve(input: &[u8]) -> std::result::Result<Value, String> {
    let request: Value = serde_json::from_slice(input)
        .map_err(|error| format!("the request is not JSON: {error}"))?;
    match request.get("op").and_then(Value::as_str) {
        Some("reanchor") => answer_reanchor(&request),
        Some("linemap") => answer_linemap(&request),
        other => Err(format!("unknown op {other:?}")),
    }
}

fn text<'a>(row: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    row.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string field `{key}`"))
}

fn number(row: &Value, key: &str) -> std::result::Result<usize, String> {
    row.get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("missing number field `{key}`"))
}

fn plain_relative(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn list_files(root: &Path) -> std::result::Result<BTreeSet<String>, String> {
    let mut files = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("cannot stat {}: {error}", entry.path().display()))?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                if let Ok(relative) = entry.path().strip_prefix(root) {
                    files.insert(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    Ok(files)
}

fn map_of(root: &Path, relative: &str) -> std::result::Result<LineMap, String> {
    let path = root.join(relative);
    let bytes =
        fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(LineMap::from_bytes(&bytes, Syntax::of_path(relative)))
}

fn claims_of(request: &Value) -> std::result::Result<Vec<Claim>, String> {
    let rows = request
        .get("claims")
        .and_then(Value::as_array)
        .ok_or("the request has no `claims` array")?;
    rows.iter()
        .map(|row| {
            Ok(Claim {
                id: text(row, "id")?.to_string(),
                file: text(row, "file")?.to_string(),
                start: number(row, "start")?,
                end: number(row, "end")?,
            })
        })
        .collect()
}

fn answer_reanchor(request: &Value) -> std::result::Result<Value, String> {
    let before_root = Path::new(text(request, "before")?);
    let after_root = Path::new(text(request, "after")?);
    let claims = claims_of(request)?;
    let before_names = list_files(before_root)?;
    let after_names = list_files(after_root)?;
    let mut before: BTreeMap<String, LineMap> = BTreeMap::new();
    for claim in &claims {
        if before_names.contains(&claim.file)
            && plain_relative(&claim.file)
            && !before.contains_key(&claim.file)
        {
            before.insert(claim.file.clone(), map_of(before_root, &claim.file)?);
        }
    }
    let missing = before.keys().any(|file| !after_names.contains(file));
    let mut after: BTreeMap<String, LineMap> = BTreeMap::new();
    for name in &after_names {
        let wanted = before.contains_key(name) || (missing && !before_names.contains(name));
        if wanted && plain_relative(name) {
            after.insert(name.clone(), map_of(after_root, name)?);
        }
    }
    let commit = request.get("kind").and_then(Value::as_str) == Some("commit");
    let answer = reanchor(&before, &after, &before_names, &claims, commit);
    Ok(render(&answer))
}

fn spot_json(spot: &Spot) -> Value {
    json!({"file": spot.file, "start": spot.start, "end": spot.end})
}

fn render(answer: &Answer) -> Value {
    let claims: Vec<Value> = answer
        .placements
        .iter()
        .map(|placement| match &placement.spot {
            Some(spot) => {
                json!({"id": placement.id, "file": spot.file, "start": spot.start, "end": spot.end})
            }
            None => json!({"id": placement.id, "deleted": true}),
        })
        .collect();
    let uncovered: Vec<Value> = answer.uncovered.iter().map(spot_json).collect();
    json!({"claims": claims, "uncovered": uncovered})
}

fn answer_linemap(request: &Value) -> std::result::Result<Value, String> {
    let store = Path::new(text(request, "store")?);
    let files = request
        .get("files")
        .and_then(Value::as_array)
        .ok_or("the request has no `files` array")?;
    let mut maps = Vec::new();
    for row in files {
        let path = text(row, "path")?;
        let bytes = fs::read(path).map_err(|error| format!("cannot read {path}: {error}"))?;
        let stored = object::put(store, &bytes, Syntax::of_path(path))
            .map_err(|error| format!("cannot write the line map of {path}: {error}"))?;
        maps.push(json!({
            "path": path,
            "lines": stored.lines,
            "object": stored.name,
            "bytes": stored.bytes,
            "created": stored.created,
        }));
    }
    Ok(json!({"maps": maps}))
}

/// One claim to follow. No lines means the claim takes the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracked {
    pub path: String,
    pub lines: Option<(u32, u32)>,
}

/// What changed in one file since its baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// The baseline holds no such file, so the whole of it is new.
    New,
    /// Runs of changed lines, 1-based and inclusive, that no live claim covers.
    /// Empty when claims cover every changed line.
    Lines(Vec<(u32, u32)>),
    /// The baseline holds the file and the working tree does not.
    Gone,
}

/// Where every claim stands now and what changed around them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followed {
    /// One entry per tracked claim, in order; `None` is a claim no fingerprint
    /// carried.
    pub placed: Vec<Option<Tracked>>,
    /// Every file whose bytes differ from the baseline, by path.
    pub moved: BTreeMap<String, Moved>,
}

/// Follow claims from a recorded baseline to the working bytes, in process.
///
/// `recorded` names each baseline file's content hash and `load` reads the line
/// map kept for it, which is asked for only when the file changed. A file whose
/// hash still matches keeps its claims where they are.
pub fn follow(
    recorded: &BTreeMap<String, String>,
    load: &dyn Fn(&str) -> Result<LineMap>,
    current: &BTreeMap<String, Vec<u8>>,
    claims: &[Tracked],
) -> Result<Followed> {
    let mut same: BTreeSet<&String> = BTreeSet::new();
    let mut before: BTreeMap<String, LineMap> = BTreeMap::new();
    let mut after: BTreeMap<String, LineMap> = BTreeMap::new();
    let mut moved: BTreeMap<String, Moved> = BTreeMap::new();
    let map_now = |path: &str, bytes: &[u8]| LineMap::from_bytes(bytes, Syntax::of_path(path));
    for (path, hash) in recorded {
        match current.get(path) {
            Some(bytes) if &file_hash_hex(bytes) == hash => {
                same.insert(path);
            }
            Some(bytes) => {
                before.insert(path.clone(), load(path)?);
                after.insert(path.clone(), map_now(path, bytes));
            }
            None => {
                moved.insert(path.clone(), Moved::Gone);
                if claims.iter().any(|claim| &claim.path == path) {
                    before.insert(path.clone(), load(path)?);
                }
            }
        }
    }
    let follows_a_rename = moved.keys().any(|path| before.contains_key(path));
    for (path, bytes) in current {
        if !recorded.contains_key(path) {
            moved.insert(path.clone(), Moved::New);
            if follows_a_rename {
                after.insert(path.clone(), map_now(path, bytes));
            }
        }
    }

    let asked: Vec<Claim> = claims
        .iter()
        .enumerate()
        .filter_map(|(index, claim)| {
            let length = before.get(&claim.path)?.len();
            let (start, end) = claim
                .lines
                .map_or((1, length), |(start, end)| (start as usize, end as usize));
            Some(Claim {
                id: index.to_string(),
                file: claim.path.clone(),
                start,
                end,
            })
        })
        .collect();
    let names: BTreeSet<String> = recorded.keys().cloned().collect();
    let answer = reanchor(&before, &after, &names, &asked, false);
    let spots: BTreeMap<String, Option<Spot>> = answer
        .placements
        .into_iter()
        .map(|placement| (placement.id, placement.spot))
        .collect();

    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    let placed: Vec<Option<Tracked>> = claims
        .iter()
        .enumerate()
        .map(|(index, claim)| {
            if same.contains(&claim.path) {
                return Some(claim.clone());
            }
            let spot = spots.get(&index.to_string()).cloned().flatten();
            if claim.lines.is_none() && after.contains_key(&claim.path) {
                return Some(claim.clone());
            }
            let spot = spot?;
            if spot.file != claim.path {
                renamed.insert(spot.file.clone(), claim.path.clone());
            }
            Some(Tracked {
                path: spot.file,
                lines: claim.lines.map(|_| (spot.start as u32, spot.end as u32)),
            })
        })
        .collect();

    for (path, now) in &after {
        let source = if recorded.contains_key(path) {
            path
        } else if let Some(source) = renamed.get(path) {
            source
        } else {
            continue;
        };
        let runs = uncovered_runs(&Alignment::between(&before[source], now), path, &placed);
        moved.insert(path.clone(), Moved::Lines(runs));
    }
    Ok(Followed { placed, moved })
}

/// The runs of changed new lines no placed claim on this path covers.
fn uncovered_runs(
    alignment: &Alignment,
    path: &str,
    placed: &[Option<Tracked>],
) -> Vec<(u32, u32)> {
    let covering: Vec<&Tracked> = placed
        .iter()
        .flatten()
        .filter(|claim| claim.path == path)
        .collect();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (index, changed) in alignment.new_changed.iter().enumerate() {
        let line = index as u32 + 1;
        let covered = covering.iter().any(|claim| {
            claim
                .lines
                .is_none_or(|(start, end)| start <= line && line <= end)
        });
        if !*changed || covered {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.1 + 1 == line => run.1 = line,
            _ => runs.push((line, line)),
        }
    }
    runs
}

/// The content hash a line map is keyed by, in lowercase hex.
pub fn file_hash_hex(bytes: &[u8]) -> String {
    object::file_hash(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rigs/reanchor-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn request(root: &Path, kind: &str, claims: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "v": 1,
            "op": "reanchor",
            "kind": kind,
            "before": root.join("before").display().to_string(),
            "after": root.join("after").display().to_string(),
            "claims": claims,
        }))
        .unwrap()
    }

    #[test]
    fn the_command_is_registered_only_with_the_feature() {
        assert_eq!(commands().len(), 1);
        assert_eq!(commands()[0].name, "reanchor");
        assert!(crate::registry().iter().any(|spec| spec.name == "reanchor"));
    }

    #[test]
    fn a_claim_is_moved_lost_or_followed_across_a_rename() {
        let root = scratch("moved-lost-renamed");
        write(&root, "before/a.rs", "one\ntwo\nthree\nfour\n");
        write(&root, "after/a.rs", "zero\none\ntwo\nfour\n");
        let body: String = (0..20)
            .map(|line| format!("statement {line} of the module\n"))
            .collect();
        write(&root, "before/old/b.rs", &body);
        write(&root, "after/new/b.rs", &body);
        let claims = json!([
            {"id": "moved", "file": "a.rs", "start": 1, "end": 2},
            {"id": "lost", "file": "a.rs", "start": 3, "end": 3},
            {"id": "renamed", "file": "old/b.rs", "start": 5, "end": 6},
            {"id": "absent", "file": "missing.rs", "start": 1, "end": 1},
        ]);
        let reply = serve(&request(&root, "commit", claims)).unwrap();
        let rows = reply["claims"].as_array().unwrap();
        assert_eq!(
            rows[0],
            json!({"id": "moved", "file": "a.rs", "start": 2, "end": 3})
        );
        assert_eq!(rows[1], json!({"id": "lost", "deleted": true}));
        assert_eq!(
            rows[2],
            json!({"id": "renamed", "file": "new/b.rs", "start": 5, "end": 6})
        );
        assert_eq!(rows[3], json!({"id": "absent", "deleted": true}));
        assert_eq!(
            reply["uncovered"],
            json!([{"file": "a.rs", "start": 1, "end": 1}])
        );
    }

    #[test]
    fn a_chain_case_reports_no_uncovered_lines() {
        let root = scratch("chain-no-uncovered");
        write(&root, "before/a.rs", "one\ntwo\n");
        write(&root, "after/a.rs", "zero\none\ntwo\n");
        let claims = json!([{"id": "c", "file": "a.rs", "start": 1, "end": 1}]);
        let reply = serve(&request(&root, "chain", claims)).unwrap();
        assert_eq!(reply["uncovered"], json!([]));
    }

    #[test]
    fn a_malformed_request_is_refused_with_a_reason() {
        assert!(serve(b"not json").is_err());
        assert!(serve(b"{\"op\":\"reanchor\"}").is_err());
        assert!(serve(b"{\"op\":\"nothing\"}")
            .unwrap_err()
            .contains("unknown op"));
        let root = scratch("malformed");
        let missing = request(&root, "commit", json!([{"id": "c", "file": "a.rs"}]));
        assert!(serve(&missing).is_err());
    }

    #[test]
    fn a_linemap_request_stores_four_bytes_per_line_and_reports_a_repeat_as_not_created() {
        let root = scratch("linemap-op");
        write(&root, "src/x.rs", "a\nb\nc\nd\n");
        let file = root.join("src/x.rs").display().to_string();
        let ask = serde_json::to_vec(&json!({
            "v": 1,
            "op": "linemap",
            "store": root.join("store").display().to_string(),
            "files": [{"path": file}],
        }))
        .unwrap();
        let first = serve(&ask).unwrap();
        let again = serve(&ask).unwrap();
        assert_eq!(first["maps"][0]["lines"], json!(4));
        assert_eq!(first["maps"][0]["created"], json!(true));
        assert_eq!(again["maps"][0]["created"], json!(false));
        assert_eq!(first["maps"][0]["object"], again["maps"][0]["object"]);
        let bytes = first["maps"][0]["bytes"].as_u64().unwrap();
        assert!((4 * 4 + 33..4 * 4 + 33 + 40).contains(&bytes), "{bytes}");
    }
}
