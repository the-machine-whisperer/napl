use std::collections::BTreeSet;
use std::path::Path;

use napl_store::hash::content_hash;
use serde_json::{json, Map, Value};

use crate::version::CONTRACT_VERSION;

pub const POLICY_FILE: &str = ".napl/policy.json";
pub const POLICY_INVALID_EXIT: i32 = 36;
const UNSUPPORTED_VERSION_EXIT: i32 = 24;
const MAX_POLICY_BYTES: usize = 64 * 1024;
const MAX_APPROVERS: usize = 32;
const MAX_PRINCIPAL_ID: usize = 128;
const ROLES: [&str; 3] = ["reviewer", "owner", "contributor"];

enum Rule {
    Flag,
    Count(i64, i64),
    Choice(&'static [&'static str]),
    Approvers,
    Kinds,
    Group(&'static [(&'static str, Rule)]),
}

const REVIEW: &[(&str, Rule)] = &[
    ("minApprovals", Rule::Count(1, 10)),
    ("approvers", Rule::Approvers),
    ("viaPr", Rule::Flag),
];

const AUTO_GUARDS: &[(&str, Rule)] = &[
    ("maxChangedSentences", Rule::Count(0, 1000)),
    ("forbidKinds", Rule::Kinds),
    ("forbidRemove", Rule::Flag),
];

const DRIFT: &[(&str, Rule)] = &[("ci", Rule::Choice(&["warn", "block"]))];

const PENDING: &[(&str, Rule)] = &[
    ("proposed", Rule::Choice(&["warn", "fail"])),
    ("approvedUnrealized", Rule::Choice(&["warn", "fail"])),
];

const CI: &[(&str, Rule)] = &[("pendingProposals", Rule::Group(PENDING))];

const FIELDS: &[(&str, Rule)] = &[
    ("mode", Rule::Choice(&["review", "auto"])),
    ("review", Rule::Group(REVIEW)),
    ("autoGuards", Rule::Group(AUTO_GUARDS)),
    ("commitGate", Rule::Choice(&["undispositioned", "off"])),
    ("drift", Rule::Group(DRIFT)),
    ("ci", Rule::Group(CI)),
    ("excerpts", Rule::Choice(&["none", "rationale"])),
    ("rawSync", Rule::Flag),
    ("preToolGate", Rule::Choice(&["off", "commit"])),
    ("localRetentionDays", Rule::Count(1, 3650)),
];

const REFUSED: [(&str, &str, &str, &str); 3] = [
    (
        "/review/viaPr",
        "review.viaPr",
        "true",
        "review.viaPr cannot be true, because a pull request review does not count as an approval: name who must approve in review.approvers",
    ),
    (
        "/rawSync",
        "rawSync",
        "true",
        "rawSync cannot be true, because raw prompts never sync: leave it out or set it to false",
    ),
    (
        "/excerpts",
        "excerpts",
        r#""prompt""#,
        r#"excerpts cannot be "prompt": use "rationale" or "none""#,
    ),
];

const KINDS: [&str; 3] = ["spec", "anchored", "generated"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFailure {
    pub outcome: &'static str,
    pub exit_code: i32,
    pub detail: String,
    pub field: Option<String>,
}

struct Problem {
    path: String,
    detail: String,
}

fn problem(path: &str, detail: impl Into<String>) -> Problem {
    Problem {
        path: path.to_string(),
        detail: detail.into(),
    }
}

pub fn default_policy() -> Value {
    json!({
        "v": 1,
        "mode": "review",
        "review": {"minApprovals": 1, "approvers": ["author"], "viaPr": false},
        "autoGuards": {"maxChangedSentences": 10, "forbidKinds": ["spec"], "forbidRemove": true},
        "commitGate": "undispositioned",
        "drift": {"ci": "warn"},
        "ci": {"pendingProposals": {"proposed": "fail", "approvedUnrealized": "warn"}},
        "excerpts": "rationale",
        "rawSync": false,
        "preToolGate": "off",
        "localRetentionDays": 90,
    })
}

fn overlay(base: &mut Value, given: &Value) {
    match (base, given) {
        (Value::Object(into), Value::Object(from)) => {
            for (key, value) in from {
                match into.get_mut(key) {
                    Some(slot) => overlay(slot, value),
                    None => {
                        into.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, value) => *slot = value.clone(),
    }
}

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn spelled(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [only] => (*only).to_string(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

fn approver_is_valid(entry: &str) -> bool {
    if entry == "author" {
        return true;
    }
    if let Some(role) = entry.strip_prefix("role:") {
        return ROLES.contains(&role);
    }
    entry.strip_prefix("principal:").is_some_and(|id| {
        !id.is_empty()
            && id.len() <= MAX_PRINCIPAL_ID
            && id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '@' | '-'))
    })
}

fn check_list(
    value: &Value,
    path: &str,
    problems: &mut Vec<Problem>,
    item: fn(&str) -> bool,
    what: &str,
) -> bool {
    let Some(items) = value.as_array() else {
        problems.push(problem(path, format!("{path} must be an array of {what}")));
        return false;
    };
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (index, element) in items.iter().enumerate() {
        let at = format!("{path}[{index}]");
        match element.as_str() {
            Some(text) if item(text) => {
                if !seen.insert(text) {
                    problems.push(problem(&at, format!("{at} repeats {text:?}")));
                }
            }
            _ => problems.push(problem(&at, format!("{at} is not one of the {what}"))),
        }
    }
    true
}

fn check(value: &Value, rule: &Rule, path: &str, problems: &mut Vec<Problem>) {
    match rule {
        Rule::Flag => {
            if !value.is_boolean() {
                problems.push(problem(path, format!("{path} must be true or false")));
            }
        }
        Rule::Count(low, high) => {
            if !value.as_i64().is_some_and(|n| (*low..=*high).contains(&n)) {
                problems.push(problem(
                    path,
                    format!("{path} must be an integer from {low} to {high}"),
                ));
            }
        }
        Rule::Choice(options) => {
            if !value.as_str().is_some_and(|text| options.contains(&text)) {
                problems.push(problem(
                    path,
                    format!("{path} must be one of {}", options.join(", ")),
                ));
            }
        }
        Rule::Approvers => {
            if check_list(
                value,
                path,
                problems,
                approver_is_valid,
                "author, role:<role> or principal:<id> entries",
            ) {
                let count = value.as_array().map_or(0, Vec::len);
                if count == 0 || count > MAX_APPROVERS {
                    problems.push(problem(
                        path,
                        format!("{path} needs 1 to {MAX_APPROVERS} entries"),
                    ));
                }
            }
        }
        Rule::Kinds => {
            check_list(
                value,
                path,
                problems,
                |text| KINDS.contains(&text),
                "module kinds spec, anchored and generated",
            );
        }
        Rule::Group(fields) => check_group(value, fields, path, problems),
    }
}

fn check_group(value: &Value, fields: &[(&str, Rule)], path: &str, problems: &mut Vec<Problem>) {
    let Some(map) = value.as_object() else {
        let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
        problems.push(problem(
            path,
            format!("{path} must be an object with {}", spelled(&names)),
        ));
        return;
    };
    for (key, member) in map {
        let at = child(path, key);
        match fields.iter().find(|(name, _)| name == key) {
            Some((_, rule)) => check(member, rule, &at, problems),
            None => problems.push(problem(&at, format!("{at} is not a policy field"))),
        }
    }
}

fn skip_space(bytes: &[u8], pos: &mut usize) {
    while bytes.get(*pos).is_some_and(u8::is_ascii_whitespace) {
        *pos += 1;
    }
}

fn skip_string(bytes: &[u8], pos: &mut usize) -> String {
    *pos += 1;
    let start = *pos;
    while bytes.get(*pos).is_some_and(|byte| *byte != b'"') {
        if bytes[*pos] == b'\\' {
            *pos += 1;
        }
        *pos += 1;
    }
    let end = (*pos).min(bytes.len());
    *pos += 1;
    String::from_utf8_lossy(&bytes[start.min(end)..end]).into_owned()
}

fn scan_object(bytes: &[u8], pos: &mut usize, path: &str, found: &mut Vec<(String, usize)>) {
    *pos += 1;
    loop {
        skip_space(bytes, pos);
        match bytes.get(*pos) {
            None => break,
            Some(b'}') => {
                *pos += 1;
                break;
            }
            Some(b'"') => {
                let at = *pos;
                let key = skip_string(bytes, pos);
                let member = child(path, &key);
                found.push((member.clone(), at));
                skip_space(bytes, pos);
                *pos += 1;
                scan_value(bytes, pos, &member, found);
            }
            Some(_) => *pos += 1,
        }
    }
}

fn scan_array(bytes: &[u8], pos: &mut usize, path: &str, found: &mut Vec<(String, usize)>) {
    *pos += 1;
    let mut index = 0;
    loop {
        skip_space(bytes, pos);
        match bytes.get(*pos) {
            None => break,
            Some(b']') => {
                *pos += 1;
                break;
            }
            Some(b',') => *pos += 1,
            Some(_) => {
                let element = format!("{path}[{index}]");
                found.push((element.clone(), *pos));
                scan_value(bytes, pos, &element, found);
                index += 1;
            }
        }
    }
}

fn scan_value(bytes: &[u8], pos: &mut usize, path: &str, found: &mut Vec<(String, usize)>) {
    skip_space(bytes, pos);
    match bytes.get(*pos) {
        Some(b'{') => scan_object(bytes, pos, path, found),
        Some(b'[') => scan_array(bytes, pos, path, found),
        Some(b'"') => {
            skip_string(bytes, pos);
        }
        Some(_) => {
            while bytes.get(*pos).is_some_and(|byte| {
                !byte.is_ascii_whitespace() && !matches!(byte, b',' | b'}' | b']')
            }) {
                *pos += 1;
            }
        }
        None => {}
    }
}

fn document_offsets(bytes: &[u8]) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    let mut pos = 0;
    scan_value(bytes, &mut pos, "", &mut found);
    found
}

fn first_in_document_order(bytes: &[u8], problems: Vec<Problem>) -> Option<Problem> {
    let offsets = document_offsets(bytes);
    let position = |path: &str| {
        offsets
            .iter()
            .find(|(candidate, _)| candidate == path)
            .map_or(usize::MAX, |(_, at)| *at)
    };
    problems
        .into_iter()
        .min_by_key(|found| position(&found.path))
}

fn invalid(detail: impl Into<String>, field: Option<String>) -> PolicyFailure {
    PolicyFailure {
        outcome: "policy-invalid",
        exit_code: POLICY_INVALID_EXIT,
        detail: detail.into(),
        field,
    }
}

pub fn parse_policy(bytes: &[u8]) -> Result<Value, PolicyFailure> {
    if bytes.len() > MAX_POLICY_BYTES {
        return Err(invalid(
            format!(
                "the policy is {} bytes; the limit is {MAX_POLICY_BYTES}",
                bytes.len()
            ),
            None,
        ));
    }
    let document: Value = serde_json::from_slice(bytes)
        .map_err(|err| invalid(format!("the policy is not valid JSON: {err}"), None))?;
    let Some(map) = document.as_object() else {
        return Err(invalid("the policy must be a JSON object", None));
    };
    let mut problems: Vec<Problem> = Vec::new();
    match map.get("v") {
        None => problems.push(problem("v", "v is required")),
        Some(version) => match version.as_i64() {
            Some(1) => {}
            Some(other) => {
                return Err(PolicyFailure {
                    outcome: "unsupported-version",
                    exit_code: UNSUPPORTED_VERSION_EXIT,
                    detail: format!(
                        "policy version {other} is not supported; this build reads version 1"
                    ),
                    field: Some("v".to_string()),
                });
            }
            None => problems.push(problem("v", "v must be the integer 1")),
        },
    }
    for (pointer, field, refused, why) in REFUSED {
        if holds_refused(&document, pointer, refused) {
            problems.push(problem(field, why));
        }
    }
    for (key, member) in map {
        if key == "v" {
            continue;
        }
        match FIELDS.iter().find(|(name, _)| name == key) {
            Some((_, rule)) => check(member, rule, key, &mut problems),
            None => problems.push(problem(key, format!("{key} is not a policy field"))),
        }
    }
    if let Some(first) = first_in_document_order(bytes, problems) {
        return Err(invalid(first.detail, Some(first.path)));
    }
    let mut effective = default_policy();
    overlay(&mut effective, &document);
    Ok(effective)
}

fn holds_refused(document: &Value, pointer: &str, refused: &str) -> bool {
    document.pointer(pointer).map(Value::to_string).as_deref() == Some(refused)
}

pub fn refused_values(bytes: &[u8]) -> Vec<(&'static str, &'static str)> {
    let Ok(document) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    REFUSED
        .into_iter()
        .filter(|(pointer, _, refused, _)| holds_refused(&document, pointer, refused))
        .map(|(_, field, _, why)| (field, why))
        .collect()
}

pub fn parse_held_policy(bytes: &[u8]) -> Result<Value, PolicyFailure> {
    let Ok(mut document) = serde_json::from_slice::<Value>(bytes) else {
        return parse_policy(bytes);
    };
    let defaults = default_policy();
    for (pointer, _, refused, _) in REFUSED {
        if !holds_refused(&document, pointer, refused) {
            continue;
        }
        if let (Some(slot), Some(usual)) =
            (document.pointer_mut(pointer), defaults.pointer(pointer))
        {
            *slot = usual.clone();
        }
    }
    parse_policy(document.to_string().as_bytes())
}

pub fn load_policy_file(workspace: &Path) -> Result<(Value, Option<String>), PolicyFailure> {
    let path = workspace.join(POLICY_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((default_policy(), None))
        }
        Err(err) => {
            return Err(invalid(
                format!("the policy file is unreadable: {err}"),
                None,
            ))
        }
    };
    let effective = parse_policy(&bytes)?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| invalid("the policy is not valid UTF-8", None))?;
    Ok((effective, Some(content_hash(text))))
}

pub fn policy_read(
    source: &str,
    hash: Option<&str>,
    effective: &Value,
    head_changed: Option<bool>,
) -> Value {
    let mut read = Map::new();
    read.insert("v".to_string(), json!(1));
    read.insert("source".to_string(), json!(source));
    read.insert(
        "policyHash".to_string(),
        hash.map_or(Value::Null, |text| json!(text)),
    );
    read.insert("effective".to_string(), effective.clone());
    read.insert(
        "headPolicyChanged".to_string(),
        head_changed.map_or(Value::Null, |changed| json!(changed)),
    );
    Value::Object(read)
}

pub fn failure_json(failure: &PolicyFailure, source: &str) -> Value {
    json!({
        "v": 1,
        "contractVersion": CONTRACT_VERSION,
        "outcome": failure.outcome,
        "detail": failure.detail,
        "exitCode": failure.exit_code,
        "source": source,
        "field": failure.field,
    })
}
