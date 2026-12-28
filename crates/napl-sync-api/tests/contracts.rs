use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

const SCHEMA: &str = include_str!("../migrations/0001_schema.sql");
const MINIMUM_PER_KIND: usize = 5;
const ACTIONS: [&str; 4] = ["ref.cas", "policy.set", "decision", "erase"];
const MEMBER_ACTION: &str = "member.";
const REQUIRED: [&str; 8] = [
    "v",
    "at",
    "org",
    "project",
    "actor",
    "action",
    "target",
    "requestId",
];

struct Column {
    kind: String,
    nullable: bool,
}

fn columns() -> BTreeMap<String, Column> {
    let table = SCHEMA
        .split_once("create table audit (")
        .and_then(|(_, rest)| rest.split_once("\n);"))
        .expect("the migration creates the audit table")
        .0;
    table
        .lines()
        .filter_map(|line| {
            let mut words = line.trim().trim_end_matches(',').split_whitespace();
            let (name, kind) = (words.next()?, words.next()?);
            let rest: Vec<&str> = words.collect();
            let nullable = rest.first() == Some(&"null");
            Some((
                name.to_string(),
                Column {
                    kind: kind.to_string(),
                    nullable,
                },
            ))
        })
        .collect()
}

fn member_of(column: &str) -> &str {
    if column == "request_id" {
        "requestId"
    } else {
        column
    }
}

fn check(record: &Map<String, Value>, columns: &BTreeMap<String, Column>) -> Result<(), String> {
    for name in REQUIRED {
        if record.get(name).is_none_or(Value::is_null) {
            return Err(format!("{name} is missing"));
        }
    }
    for (name, value) in record {
        let (column_name, column) = columns
            .iter()
            .find(|(column, _)| member_of(column) == name && column.as_str() != "seq")
            .ok_or_else(|| format!("{name} is not a column"))?;
        let typed = match column.kind.as_str() {
            "smallint" => value.as_i64().is_some(),
            _ => value.is_string(),
        };
        if !(typed || (column.nullable && value.is_null())) {
            return Err(format!("{column_name} holds {value}"));
        }
    }
    let action = record["action"].as_str().unwrap_or_default();
    (ACTIONS.contains(&action) || action.starts_with(MEMBER_ACTION))
        .then_some(())
        .ok_or_else(|| format!("{action:?} is not an I-16 action"))
}

fn fixtures() -> Vec<(String, bool, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/I-16");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the I-16 fixtures are readable")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .expect("a name")
                .to_string_lossy()
                .into_owned();
            let valid = name.starts_with("valid-");
            assert!(valid || name.starts_with("invalid-"), "{name}");
            let text = std::fs::read_to_string(path).expect("readable");
            (name, valid, serde_json::from_str(&text).expect("JSON"))
        })
        .collect()
}

#[test]
fn i16_audit_records_fit_the_audit_table_the_service_writes() {
    let columns = columns();
    assert_eq!(
        columns.len(),
        11,
        "the audit table changed; revisit the I-16 fixtures"
    );
    let found = fixtures();
    for wanted in [true, false] {
        assert!(
            found
                .iter()
                .filter(|(_, valid, _)| *valid == wanted)
                .count()
                >= MINIMUM_PER_KIND
        );
    }
    for (name, valid, fixture) in found {
        let record = fixture["record"].as_object().expect("a record");
        let verdict = check(record, &columns);
        assert_eq!(verdict.is_ok(), valid, "{name}: {verdict:?}");
    }
}

/// The fixture is shared with crate `napl`, which still takes `viaPr`.
const REFUSED_HOSTED: &str = "valid-03-team.json";

#[test]
fn i10_policies_are_taken_or_refused_and_the_one_with_via_pr_is_refused() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/I-10");
    let mut seen = 0;
    for entry in std::fs::read_dir(dir).expect("the I-10 fixtures are readable") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .into_owned();
        let fixture: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("readable")).expect("JSON");
        let taken = napl_sync_api::policy::accept(&fixture["policy"]);
        if name == REFUSED_HOSTED {
            let refused = taken.expect_err("viaPr is not offered");
            assert_eq!(refused.field, "review.viaPr", "{}", refused.detail);
            assert!(refused.detail.contains("approvers"), "{}", refused.detail);
            seen += 1;
        } else {
            assert_eq!(
                taken.is_ok(),
                name.starts_with("valid-"),
                "{name}: {taken:?}"
            );
        }
    }
    assert_eq!(seen, 1);
}
