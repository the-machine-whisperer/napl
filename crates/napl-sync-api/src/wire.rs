use napl_store::store_hash::ObjectKind;
use serde_json::{json, Map, Value};

pub const CONTRACT_VERSION: u32 = napl::version::CONTRACT_VERSION;
pub const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;
pub const BODY_SECONDS: u64 = 60;
pub const MAX_BATCH_OBJECTS: usize = 256;
/// One object of the largest size and its header fit.
pub const MAX_BATCH_BYTES: usize = MAX_OBJECT_BYTES + 64 * 1024;
/// A header of a part and its line feed fit well within this.
const PART_HEADER_BYTES: usize = 100;
pub const MAX_NAMES: usize = 10_000;
pub const MAX_EDGES: usize = 1_000;
pub const EVENT_LIMIT_MAX: i64 = 1000;
pub const WAIT_MAX_SECONDS: u64 = 30;
pub const WAIT_DEFAULT_SECONDS: u64 = 25;
pub const REASON_MAX: usize = 200;
pub const CAS_MEMBERS: [&str; 9] = [
    "v",
    "expected",
    "next",
    "closure",
    "promised",
    "decisions",
    "reason",
    "reset",
    "records",
];

#[derive(Debug, Clone, PartialEq)]
pub struct SyncError {
    pub status: u16,
    pub outcome: &'static str,
    pub detail: String,
    pub extra: Map<String, Value>,
    /// The size of what was refused when that is not the request's body. It is
    /// for the audit row and no part of the answer.
    pub refused_size: Option<u64>,
}

impl SyncError {
    pub fn new(status: u16, outcome: &'static str, detail: impl Into<String>) -> SyncError {
        SyncError {
            status,
            outcome,
            detail: detail.into(),
            extra: Map::new(),
            refused_size: None,
        }
    }

    pub fn with(mut self, key: &str, value: Value) -> SyncError {
        self.extra.insert(key.to_string(), value);
        self
    }

    pub fn body(&self) -> Value {
        let mut body = Map::new();
        body.insert("v".to_string(), json!(1));
        body.insert("contractVersion".to_string(), json!(CONTRACT_VERSION));
        body.insert("status".to_string(), json!(self.status));
        body.insert("outcome".to_string(), json!(self.outcome));
        body.insert("detail".to_string(), json!(self.detail));
        for (key, value) in &self.extra {
            body.insert(key.clone(), value.clone());
        }
        Value::Object(body)
    }
}

pub fn usage(detail: impl Into<String>) -> SyncError {
    SyncError::new(400, "usage", detail)
}

pub fn unsupported_version() -> SyncError {
    SyncError::new(400, "unsupported-version", "the request v is not 1")
}

pub fn ref_name_invalid(name: &str) -> SyncError {
    SyncError::new(
        400,
        "ref-name-invalid",
        format!("`{name}` is not a valid ref name"),
    )
}

pub fn unauthenticated() -> SyncError {
    SyncError::new(401, "unauthenticated", "no valid bearer token")
}

pub fn ref_server_owned(name: &str) -> SyncError {
    SyncError::new(
        403,
        "ref-server-owned",
        format!("{name} is written only by the server"),
    )
}

pub fn object_absent(name: &str) -> SyncError {
    SyncError::new(404, "object-absent", format!("object {name} is not stored"))
}

pub fn project_absent() -> SyncError {
    SyncError::new(404, "project-absent", "no such project")
}

pub fn cas_conflict(current: Option<&str>, version: i64, reason: &'static str) -> SyncError {
    let detail = match reason {
        "stale-expected" => "expected is not the hosted value",
        _ => "next does not descend from the hosted value",
    };
    SyncError::new(409, "cas-conflict", detail)
        .with("current", json!(current))
        .with("version", json!(version))
        .with("reason", json!(reason))
}

pub fn resource_limit(size: usize) -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        format!("{size} bytes exceed the {MAX_OBJECT_BYTES} byte object limit"),
    )
}

pub fn batch_too_large() -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        format!("a batch is at most {MAX_BATCH_OBJECTS} objects and {MAX_BATCH_BYTES} bytes"),
    )
}

pub fn too_many_edges(count: usize) -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        format!("the object names {count} others, more than the {MAX_EDGES} one object may name"),
    )
}

pub fn too_many_tokens(most: i64) -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        format!("the project has {most} live tokens, the most it may have: let one expire or revoke one"),
    )
}

pub fn tokens_in_a_row(most: usize) -> SyncError {
    SyncError::new(
        413,
        "resource-limit",
        format!(
            "{most} tokens were made one with the next, the most there may be: make one signed in"
        ),
    )
}

pub fn body_timeout() -> SyncError {
    SyncError::new(
        408,
        "body-timeout",
        format!("the body did not arrive within {BODY_SECONDS} seconds"),
    )
}

pub fn envelope_invalid(detail: impl Into<String>) -> SyncError {
    SyncError::new(422, "envelope-invalid", detail)
}

/// Names the kind only when the store knows it: the answer holds no other text
/// of the object.
pub fn kind_not_syncable(kind: &str) -> SyncError {
    let (kind, detail) = match ObjectKind::from_wire(kind) {
        Some(_) => (kind, format!("kind {kind} is not synced for this project")),
        None => (
            "unknown",
            "the kind is unknown and is not synced".to_string(),
        ),
    };
    SyncError::new(422, "kind-not-syncable", detail).with("kind", json!(kind))
}

pub fn body_not_syncable(kind: &str) -> SyncError {
    SyncError::new(
        422,
        "member-not-syncable",
        format!("the {kind} is not a JSON object"),
    )
    .with("kind", json!(kind))
}

pub fn member_not_syncable(kind: &str) -> SyncError {
    SyncError::new(
        422,
        "member-not-syncable",
        format!("the {kind} holds a member that is not synced"),
    )
    .with("kind", json!(kind))
}

pub fn code_not_syncable(names: &[String]) -> SyncError {
    SyncError::new(
        422,
        "code-not-syncable",
        "code is not synced for this project",
    )
    .with("names", json!(names))
}

pub fn draft_not_syncable(names: &[String]) -> SyncError {
    SyncError::new(
        422,
        "draft-not-syncable",
        "no approved decision names this proposal",
    )
    .with("names", json!(names))
}

pub fn closure_missing(missing: &[String]) -> SyncError {
    SyncError::new(
        422,
        "closure-missing",
        format!("{} objects of the closure are not stored", missing.len()),
    )
    .with("missing", json!(missing))
}

pub fn promised_uploaded(names: &[String]) -> SyncError {
    SyncError::new(
        422,
        "promised-uploaded",
        "a promised object is stored for this project",
    )
    .with("names", json!(names))
}

pub fn promised_invalid(names: &[String]) -> SyncError {
    SyncError::new(
        422,
        "promised-invalid",
        "a promised object is not reached through a promisable edge",
    )
    .with("names", json!(names))
}

pub fn kind_mismatch(detail: impl Into<String>) -> SyncError {
    SyncError::new(422, "kind-mismatch", detail)
}

pub fn decision_invalid(detail: impl Into<String>) -> SyncError {
    SyncError::new(422, "decision-invalid", detail)
}

pub fn reset_not_allowed() -> SyncError {
    SyncError::new(
        422,
        "reset-not-allowed",
        "reset applies to branches/* refs only",
    )
}

pub fn unavailable(detail: impl Into<String>) -> SyncError {
    SyncError::new(503, "unavailable", detail).with("retryAfterSeconds", json!(1))
}

/// The answer of an ending whose second part failed: the access is gone for
/// good, only what was in flight is not known to be over.
pub fn ended_but(_: SyncError) -> SyncError {
    unavailable(
        "the access has ended, but it is not sure that everything sent before is over: wait a moment before you rely on it",
    )
}

pub fn frozen() -> SyncError {
    SyncError::new(503, "frozen", "the project is frozen").with(
        "message",
        json!("This project takes no changes for now: the operator of this server has frozen it. Reading and signing in go on."),
    )
}

pub fn suspended() -> SyncError {
    SyncError::new(403, "suspended", "the project is suspended").with(
        "message",
        json!("The operator of this server has suspended this project. Nothing in it can be read or changed until they resume it."),
    )
}

pub fn quota_exceeded(used: i64, limit: i64, size: usize) -> SyncError {
    SyncError::new(
        413,
        "quota-exceeded",
        format!("{size} more bytes do not fit: the project holds {used} of {limit} bytes"),
    )
    .with(
        "message",
        json!("This project is at its storage quota. Ask the operator of this server to raise it."),
    )
}

pub fn forbidden(detail: impl Into<String>) -> SyncError {
    SyncError::new(403, "forbidden", detail)
}

pub fn secret_detected(name: &str, rules: &[String]) -> SyncError {
    SyncError::new(
        422,
        "secret-detected",
        format!("the secret scan matched {name}; nothing was stored"),
    )
    .with("rules", json!(rules))
}

pub fn policy_unsatisfied(policy: Value) -> SyncError {
    SyncError::new(
        403,
        "policy-unsatisfied",
        "every spec change this move adds has to be the landing of a proposal that decisions[] approves for this ref's policy",
    )
    .with("policy", policy)
}

pub fn policy_invalid(field: &str, detail: impl Into<String>) -> SyncError {
    SyncError::new(422, "policy-invalid", detail).with("field", json!(field))
}

pub fn last_owner() -> SyncError {
    SyncError::new(409, "last-owner", "a project keeps at least one owner")
}

pub fn authorization_pending() -> SyncError {
    SyncError::new(
        400,
        "authorization-pending",
        "the user code is not approved yet",
    )
}

pub fn slow_down(status: u16) -> SyncError {
    SyncError::new(
        status,
        "slow-down",
        "too many requests, wait before the next one",
    )
}

pub fn expired_token() -> SyncError {
    SyncError::new(400, "expired-token", "the code is unknown, used or expired")
}

pub fn access_denied() -> SyncError {
    SyncError::new(400, "access-denied", "the sign-in was refused")
}

pub fn is_hash(candidate: &str) -> bool {
    candidate.len() == 64
        && candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One object of a batch: what a PUT of it would carry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Part<'a> {
    pub name: &'a str,
    pub bytes: &'a [u8],
    pub relayed: bool,
}

fn part_length(text: &str) -> Option<usize> {
    let digits = !text.is_empty() && text.len() <= 8 && text.bytes().all(|b| b.is_ascii_digit());
    (digits && (text == "0" || !text.starts_with('0')))
        .then(|| text.parse().ok())
        .flatten()
}

fn next_part(rest: &[u8]) -> Option<(Part<'_>, &[u8])> {
    let head = &rest[..rest.len().min(PART_HEADER_BYTES)];
    let end = head.iter().position(|byte| *byte == b'\n')?;
    let mut words = std::str::from_utf8(&rest[..end]).ok()?.split(' ');
    let name = words.next().filter(|name| is_hash(name))?;
    let length = part_length(words.next()?)?;
    let relayed = match words.next() {
        None => false,
        Some("relayed") => true,
        Some(_) => return None,
    };
    if words.next().is_some() {
        return None;
    }
    let (bytes, left) = rest[end + 1..].split_at_checked(length)?;
    Some((
        Part {
            name,
            bytes,
            relayed,
        },
        left,
    ))
}

/// Takes the whole body of a batch apart before any of it is judged. Each part
/// is `name SP length [SP "relayed"] LF bytes` and has one reading only.
pub fn parse_batch(body: &[u8]) -> Result<Vec<Part<'_>>, SyncError> {
    let mut parts = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        if parts.len() == MAX_BATCH_OBJECTS {
            return Err(batch_too_large());
        }
        let (part, left) = next_part(rest).ok_or_else(|| {
            usage(format!(
                "part {} of the batch is malformed",
                parts.len() + 1
            ))
        })?;
        parts.push(part);
        rest = left;
    }
    if parts.is_empty() {
        return Err(usage("a batch holds at least one object"));
    }
    Ok(parts)
}

pub fn is_request_id(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate.len() <= 128
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_body_carries_v_contract_version_status_outcome_detail_and_extras() {
        let body = cas_conflict(Some("a"), 7, "non-fast-forward").body();
        assert_eq!(body["v"], 1);
        assert_eq!(body["contractVersion"], CONTRACT_VERSION);
        assert_eq!(body["status"], 409);
        assert_eq!(body["outcome"], "cas-conflict");
        assert_eq!(body["current"], "a");
        assert_eq!(body["version"], 7);
        assert_eq!(body["reason"], "non-fast-forward");
    }

    #[test]
    fn hashes_are_64_lowercase_hex() {
        assert!(is_hash(&"a".repeat(64)));
        assert!(!is_hash(&"A".repeat(64)));
        assert!(!is_hash(&"a".repeat(63)));
    }

    #[test]
    fn request_ids_follow_the_i09_charset_and_length() {
        assert!(is_request_id("rig-c1-7:x.y_z"));
        assert!(!is_request_id(""));
        assert!(!is_request_id("a b"));
        assert!(!is_request_id(&"a".repeat(129)));
    }
}
