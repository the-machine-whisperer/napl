use napl_store::store_hash::canonical_json;
use serde_json::{json, Map, Value};

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_MOVED: i32 = 12;
pub const EXIT_RESOURCE_LIMIT: i32 = 23;
pub const EXIT_CONTRACT: i32 = 24;
pub const EXIT_INTEGRITY: i32 = 25;
pub const EXIT_IO: i32 = 26;
pub const EXIT_UNAUTHENTICATED: i32 = 30;
pub const EXIT_FILTER_ABSENT: i32 = 31;
pub const EXIT_SECRET: i32 = 32;
pub const EXIT_REFUSED: i32 = 33;
pub const EXIT_UNAVAILABLE: i32 = 34;

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub outcome: &'static str,
    pub exit_code: i32,
    pub detail: String,
    pub extra: Map<String, Value>,
}

pub type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub body: Value,
    pub exit_code: i32,
    pub to_stderr: bool,
}

impl Failure {
    pub fn new(outcome: &'static str, exit_code: i32, detail: impl Into<String>) -> Failure {
        Failure {
            outcome,
            exit_code,
            detail: detail.into(),
            extra: Map::new(),
        }
    }

    pub fn with(mut self, key: &str, value: Value) -> Failure {
        self.extra.insert(key.to_string(), value);
        self
    }
}

pub fn usage(detail: impl Into<String>) -> Failure {
    Failure::new("usage", EXIT_USAGE, detail)
}

pub fn prerequisite(missing: &str, detail: impl Into<String>) -> Failure {
    Failure::new("prerequisite", EXIT_USAGE, detail).with("missing", json!(missing))
}

pub fn unavailable(detail: impl Into<String>) -> Failure {
    Failure::new("unavailable", EXIT_UNAVAILABLE, detail)
}

pub fn unauthenticated(detail: impl Into<String>) -> Failure {
    Failure::new("unauthenticated", EXIT_UNAUTHENTICATED, detail)
}

pub fn integrity(detail: impl Into<String>) -> Failure {
    Failure::new("store-integrity", EXIT_INTEGRITY, detail)
}

pub fn io_error(what: &std::path::Path, error: &std::io::Error) -> Failure {
    Failure::new("io-error", EXIT_IO, format!("{}: {error}", what.display()))
}

pub fn filter_absent() -> Failure {
    Failure::new(
        "filter-absent",
        EXIT_FILTER_ABSENT,
        "this build has no secret filter wired, so nothing may leave the machine",
    )
}

pub fn success(mut body: Map<String, Value>, outcome: &str) -> Reply {
    body.insert("v".to_string(), json!(1));
    body.insert("outcome".to_string(), json!(outcome));
    Reply {
        body: Value::Object(body),
        exit_code: EXIT_OK,
        to_stderr: false,
    }
}

pub fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub fn failed(failure: Failure) -> Reply {
    let mut body = failure.extra;
    body.insert("v".to_string(), json!(1));
    body.insert("outcome".to_string(), json!(failure.outcome));
    body.insert("detail".to_string(), json!(failure.detail));
    body.insert("exitCode".to_string(), json!(failure.exit_code));
    Reply {
        body: Value::Object(body),
        exit_code: failure.exit_code,
        to_stderr: failure.outcome == "usage",
    }
}

impl Reply {
    pub fn bytes(&self) -> Vec<u8> {
        canonical_json(&self.body)
    }
}
