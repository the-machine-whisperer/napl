#[cfg(feature = "proto-anchor")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "proto-anchor")]
use std::fs;
#[cfg(feature = "proto-anchor")]
use std::io::Read as _;
#[cfg(feature = "proto-anchor")]
use std::path::{Component, Path};

#[cfg(feature = "proto-anchor")]
use napl_store::store_linemap::anchor::{reanchor, Answer, Claim, Spot};
#[cfg(feature = "proto-anchor")]
use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
#[cfg(feature = "proto-anchor")]
use napl_store::store_linemap::object;
#[cfg(feature = "proto-anchor")]
use serde_json::{json, Value};

#[cfg(feature = "proto-anchor")]
use crate::cli::CliResult;
use crate::cli::CommandSpec;
#[cfg(feature = "proto-anchor")]
use crate::error::Result;

/// `napl reanchor` reads one JSON request on stdin and answers with one JSON
/// line: the claims placed at their new lines, and the changed lines no claim
/// covers. It only exists in a build with the cargo feature `proto-anchor`.
#[cfg(feature = "proto-anchor")]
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

#[cfg(not(feature = "proto-anchor"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "proto-anchor")]
const EXIT_REFUSED: i32 = 2;

#[cfg(feature = "proto-anchor")]
fn refuse(message: &str) -> CliResult {
    let mut stdout = serde_json::to_vec(&json!({"error": message})).unwrap_or_default();
    stdout.push(b'\n');
    CliResult {
        stdout,
        exit_code: EXIT_REFUSED,
    }
}

#[cfg(feature = "proto-anchor")]
fn reply(value: &Value) -> CliResult {
    let mut stdout = serde_json::to_vec(value).unwrap_or_default();
    stdout.push(b'\n');
    CliResult {
        stdout,
        exit_code: 0,
    }
}

#[cfg(feature = "proto-anchor")]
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

#[cfg(feature = "proto-anchor")]
fn serve(input: &[u8]) -> std::result::Result<Value, String> {
    let request: Value = serde_json::from_slice(input)
        .map_err(|error| format!("the request is not JSON: {error}"))?;
    match request.get("op").and_then(Value::as_str) {
        Some("reanchor") => answer_reanchor(&request),
        Some("linemap") => answer_linemap(&request),
        other => Err(format!("unknown op {other:?}")),
    }
}

#[cfg(feature = "proto-anchor")]
fn text<'a>(row: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    row.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string field `{key}`"))
}

#[cfg(feature = "proto-anchor")]
fn number(row: &Value, key: &str) -> std::result::Result<usize, String> {
    row.get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("missing number field `{key}`"))
}

#[cfg(feature = "proto-anchor")]
fn plain_relative(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(feature = "proto-anchor")]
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

#[cfg(feature = "proto-anchor")]
fn map_of(root: &Path, relative: &str) -> std::result::Result<LineMap, String> {
    let path = root.join(relative);
    let bytes =
        fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(LineMap::from_bytes(&bytes, Syntax::of_path(relative)))
}

#[cfg(feature = "proto-anchor")]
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

#[cfg(feature = "proto-anchor")]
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

#[cfg(feature = "proto-anchor")]
fn spot_json(spot: &Spot) -> Value {
    json!({"file": spot.file, "start": spot.start, "end": spot.end})
}

#[cfg(feature = "proto-anchor")]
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

#[cfg(feature = "proto-anchor")]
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

#[cfg(all(test, feature = "proto-anchor"))]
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
