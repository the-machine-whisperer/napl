use crate::db::db_err;
use crate::wire::{closure_missing, is_hash, usage, SyncError};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use tokio_postgres::Transaction;

pub type Records = BTreeMap<String, Vec<String>>;

pub const POLICY: &str = "policy";
pub const ABSENT: &str = "absent";
pub const MAX_FILES: usize = 25_000;
pub const MAX_LISTED: usize = 100_000;
const MAX_LEAF: usize = 128;
const AREAS: [&str; 4] = ["provenance", "proposals", "verdicts", "questions"];

pub fn safe_path(path: &str) -> bool {
    if path == POLICY {
        return true;
    }
    path.split_once('/').is_some_and(|(area, leaf)| {
        AREAS.contains(&area)
            && !leaf.is_empty()
            && leaf.len() <= MAX_LEAF
            && !leaf.starts_with('.')
            && leaf
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

fn bad(detail: &str) -> SyncError {
    usage(format!("`records` {detail}"))
}

pub fn parse(value: &Value) -> Result<Records, SyncError> {
    let files = value.as_object().ok_or_else(|| bad("is an object"))?;
    if files.len() > MAX_FILES {
        return Err(bad("names too many files"));
    }
    let mut records = Records::new();
    let mut listed = 0usize;
    for (path, names) in files {
        if !safe_path(path) {
            return Err(bad("names a file the store does not keep"));
        }
        let names = names
            .as_array()
            .ok_or_else(|| bad("lists object names"))?
            .iter()
            .map(|name| {
                name.as_str()
                    .filter(|name| is_hash(name) || (path == POLICY && *name == ABSENT))
                    .map(str::to_string)
                    .ok_or_else(|| bad("lists object names"))
            })
            .collect::<Result<Vec<String>, SyncError>>()?;
        listed += names.len();
        if listed > MAX_LISTED {
            return Err(bad("lists too many names"));
        }
        records.insert(path.clone(), names);
    }
    Ok(records)
}

pub fn object_names(records: &Records) -> Vec<String> {
    let names: BTreeSet<&String> = records
        .values()
        .flatten()
        .filter(|name| is_hash(name))
        .collect();
    names.into_iter().cloned().collect()
}

pub async fn check(
    tx: &Transaction<'_>,
    project: &str,
    records: &Records,
) -> Result<(), SyncError> {
    let wanted = object_names(records);
    let held: HashSet<String> = tx
        .query(
            "select hash from objects where project = $1 and hash = any($2)",
            &[&project, &wanted],
        )
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let missing: Vec<String> = wanted
        .into_iter()
        .filter(|name| !held.contains(name))
        .take(1000)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(closure_missing(&missing))
    }
}

pub fn stored_text(records: &Records) -> Result<String, SyncError> {
    serde_json::to_string(records).map_err(db_err)
}

pub fn read_text(text: Option<String>) -> Result<Records, SyncError> {
    match text {
        Some(text) => serde_json::from_str(&text).map_err(db_err),
        None => Ok(Records::new()),
    }
}

pub async fn stored(
    tx: &Transaction<'_>,
    project: &str,
    reference: &str,
) -> Result<Records, SyncError> {
    let row = tx
        .query_opt(
            "select records from refs where project = $1 and name = $2",
            &[&project, &reference],
        )
        .await
        .map_err(db_err)?;
    read_text(row.and_then(|row| row.get(0)))
}

pub async fn listed_by_any_ref(
    tx: &Transaction<'_>,
    project: &str,
) -> Result<Vec<String>, SyncError> {
    let rows = tx
        .query(
            "select records from refs where project = $1 and records is not null",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    let mut names = BTreeSet::new();
    for row in &rows {
        names.extend(object_names(&read_text(row.get(0))?));
    }
    Ok(names.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_record_path_never_leaves_the_store_and_only_the_policy_lists_absent() {
        let hash = "a".repeat(64);
        for bad_path in [
            "..",
            "provenance/../x",
            "objects/ab",
            "proposals/.x",
            "policy/x",
        ] {
            assert!(!safe_path(bad_path), "{bad_path}");
        }
        assert!(safe_path(POLICY) && safe_path(&format!("provenance/{hash}")));
        assert!(parse(&json!({"policy": [ABSENT, hash]})).is_ok());
        assert!(parse(&json!({"proposals/p": [ABSENT]})).is_err());
        assert!(parse(&json!({"proposals/p": ["x"]})).is_err());
    }
}
