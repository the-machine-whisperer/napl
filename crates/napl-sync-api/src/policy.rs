use crate::auth::{principal_ok, Role};
use serde_json::{Map, Value};

pub const MAX_POLICY_BYTES: usize = 64 * 1024;
const MAX_APPROVERS: usize = 32;
const KINDS: [&str; 3] = ["spec", "anchored", "generated"];
const STATES: [&str; 2] = ["warn", "fail"];
pub const DEFAULT_PROTECTED: &str = "branches/*";

/// Settings of I-10 the hosted service does not offer: where each stands, its
/// name and why. `PUT policy` refuses one that is true, a stored one reads false.
const NOT_OFFERED: [(&str, &str, &str); 2] = [
    (
        "/rawSync",
        "rawSync",
        "rawSync is not offered by the hosted service: leave it out or set it to false",
    ),
    (
        "/review/viaPr",
        "review.viaPr",
        "a pull request review does not count as an approval yet: name who must approve in review.approvers",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub field: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approver {
    Author,
    Role(Role),
    Principal(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub mode: String,
    pub min_approvals: usize,
    pub approvers: Vec<Approver>,
    pub approver_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub principal: String,
    pub role: Option<Role>,
    pub is_author: bool,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            mode: "review".to_string(),
            min_approvals: 1,
            approvers: vec![Approver::Author],
            approver_names: vec!["author".to_string()],
        }
    }
}

fn invalid(field: &str, detail: impl Into<String>) -> Invalid {
    Invalid {
        field: field.to_string(),
        detail: detail.into(),
    }
}

fn object<'a>(
    value: &'a Value,
    field: &str,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, Invalid> {
    let map = value
        .as_object()
        .ok_or_else(|| invalid(field, format!("{field} is an object")))?;
    match map.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => {
            let path = if field.is_empty() {
                key.clone()
            } else {
                format!("{field}.{key}")
            };
            Err(invalid(&path, format!("unknown field `{path}`")))
        }
        None => Ok(map),
    }
}

fn text<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, Invalid> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| allowed.contains(text))
            .map(Some)
            .ok_or_else(|| invalid(path, format!("{path} is one of {}", allowed.join(", ")))),
    }
}

fn flag(map: &Map<String, Value>, key: &str, path: &str) -> Result<Option<bool>, Invalid> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| invalid(path, format!("{path} is a boolean"))),
    }
}

fn integer(
    map: &Map<String, Value>,
    key: &str,
    path: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, Invalid> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| (min..=max).contains(number))
            .map(Some)
            .ok_or_else(|| invalid(path, format!("{path} is an integer {min}..{max}"))),
    }
}

fn parse_approver(entry: &Value) -> Result<(Approver, String), Invalid> {
    let bad = || {
        invalid(
            "review.approvers",
            "an approver is author, role:<role> or principal:<id>",
        )
    };
    let name = entry.as_str().ok_or_else(bad)?;
    let approver = if name == "author" {
        Approver::Author
    } else if let Some(role) = name.strip_prefix("role:") {
        match Role::parse(role) {
            Some(role) if role != Role::Ci => Approver::Role(role),
            _ => return Err(bad()),
        }
    } else if let Some(id) = name
        .strip_prefix("principal:")
        .filter(|id| principal_ok(id))
    {
        Approver::Principal(id.to_string())
    } else {
        return Err(bad());
    };
    Ok((approver, name.to_string()))
}

fn parse_review(value: &Value, policy: &mut Policy) -> Result<(), Invalid> {
    let map = object(value, "review", &["minApprovals", "approvers", "viaPr"])?;
    if let Some(count) = integer(map, "minApprovals", "review.minApprovals", 1, 10)? {
        policy.min_approvals = count as usize;
    }
    if let Some(value) = map.get("approvers") {
        let entries = value
            .as_array()
            .filter(|entries| (1..=MAX_APPROVERS).contains(&entries.len()))
            .ok_or_else(|| invalid("review.approvers", "review.approvers holds 1 to 32 entries"))?;
        let parsed = entries
            .iter()
            .map(parse_approver)
            .collect::<Result<Vec<_>, _>>()?;
        let mut names: Vec<String> = parsed.iter().map(|(_, name)| name.clone()).collect();
        names.sort();
        names.dedup();
        if names.len() != parsed.len() {
            return Err(invalid(
                "review.approvers",
                "review.approvers entries are unique",
            ));
        }
        policy.approvers = parsed
            .iter()
            .map(|(approver, _)| approver.clone())
            .collect();
        policy.approver_names = parsed.into_iter().map(|(_, name)| name).collect();
    }
    flag(map, "viaPr", "review.viaPr")?;
    Ok(())
}

fn parse_guards(value: &Value) -> Result<(), Invalid> {
    let map = object(
        value,
        "autoGuards",
        &["maxChangedSentences", "forbidKinds", "forbidRemove"],
    )?;
    integer(
        map,
        "maxChangedSentences",
        "autoGuards.maxChangedSentences",
        0,
        1000,
    )?;
    flag(map, "forbidRemove", "autoGuards.forbidRemove")?;
    if let Some(value) = map.get("forbidKinds") {
        let kinds = value.as_array().filter(|kinds| {
            kinds
                .iter()
                .all(|kind| kind.as_str().is_some_and(|kind| KINDS.contains(&kind)))
        });
        if kinds.is_none() {
            return Err(invalid(
                "autoGuards.forbidKinds",
                "forbidKinds holds spec, anchored or generated",
            ));
        }
    }
    Ok(())
}

pub fn parse(value: &Value) -> Result<Policy, Invalid> {
    let map = object(
        value,
        "",
        &[
            "v",
            "mode",
            "review",
            "autoGuards",
            "commitGate",
            "drift",
            "ci",
            "excerpts",
            "rawSync",
            "preToolGate",
            "localRetentionDays",
        ],
    )?;
    if map.get("v") != Some(&Value::from(1)) {
        return Err(invalid("v", "v is 1"));
    }
    let mut policy = Policy::default();
    if let Some(mode) = text(map, "mode", "mode", &["review", "auto"])? {
        policy.mode = mode.to_string();
    }
    if let Some(review) = map.get("review") {
        parse_review(review, &mut policy)?;
    }
    if let Some(guards) = map.get("autoGuards") {
        parse_guards(guards)?;
    }
    text(map, "commitGate", "commitGate", &["undispositioned", "off"])?;
    if let Some(drift) = map.get("drift") {
        text(
            object(drift, "drift", &["ci"])?,
            "ci",
            "drift.ci",
            &STATES_DRIFT,
        )?;
    }
    if let Some(ci) = map.get("ci") {
        let ci = object(ci, "ci", &["pendingProposals"])?;
        if let Some(pending) = ci.get("pendingProposals") {
            let pending = object(
                pending,
                "ci.pendingProposals",
                &["proposed", "approvedUnrealized"],
            )?;
            text(pending, "proposed", "ci.pendingProposals.proposed", &STATES)?;
            text(
                pending,
                "approvedUnrealized",
                "ci.pendingProposals.approvedUnrealized",
                &STATES,
            )?;
        }
    }
    text(
        map,
        "excerpts",
        "excerpts",
        &["none", "rationale", "prompt"],
    )?;
    flag(map, "rawSync", "rawSync")?;
    text(map, "preToolGate", "preToolGate", &["off", "commit"])?;
    integer(map, "localRetentionDays", "localRetentionDays", 1, 3650)?;
    Ok(policy)
}

/// Judges a policy an owner is setting: I-10, less what is not offered.
pub fn accept(value: &Value) -> Result<Policy, Invalid> {
    let policy = parse(value)?;
    for (pointer, field, why) in NOT_OFFERED {
        if value.pointer(pointer) == Some(&Value::Bool(true)) {
            return Err(invalid(field, why));
        }
    }
    Ok(policy)
}

/// Makes a stored document say what the service does with it.
pub fn effective(document: &mut Value) {
    for (pointer, _, _) in NOT_OFFERED {
        if let Some(setting) = document.pointer_mut(pointer) {
            *setting = Value::Bool(false);
        }
    }
}

const STATES_DRIFT: [&str; 2] = ["warn", "block"];

pub fn ref_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

impl Policy {
    pub fn requires_independent_approval(&self) -> bool {
        self.mode == "review"
            && (self.min_approvals > 1
                || self
                    .approvers
                    .iter()
                    .any(|approver| *approver != Approver::Author))
    }

    fn matches(&self, candidate: &Candidate) -> bool {
        self.approvers.iter().any(|approver| match approver {
            Approver::Author => candidate.is_author,
            Approver::Role(role) => !candidate.is_author && candidate.role == Some(*role),
            Approver::Principal(id) => {
                !candidate.is_author && candidate.role.is_some() && &candidate.principal == id
            }
        })
    }

    pub fn satisfied_by(&self, candidates: &[Candidate]) -> Vec<String> {
        let mut principals: Vec<String> = candidates
            .iter()
            .filter(|candidate| self.matches(candidate))
            .map(|candidate| candidate.principal.clone())
            .collect();
        principals.sort();
        principals.dedup();
        principals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_i10_valid_examples_parse_and_the_invalid_ones_are_refused() {
        assert_eq!(
            parse(&json!({"v": 1})).expect("defaults"),
            Policy::default()
        );
        let strict = json!({"v": 1, "review": {"minApprovals": 2, "approvers": ["role:reviewer", "principal:lead@example.org"], "viaPr": true}, "ci": {"pendingProposals": {"proposed": "fail", "approvedUnrealized": "fail"}}});
        assert!(parse(&strict)
            .expect("strict")
            .requires_independent_approval());
        for (bad, field) in [
            (
                json!({"v": 1, "ci": {"pendingProposals": "fail"}}),
                "ci.pendingProposals",
            ),
            (
                json!({"v": 1, "review": {"approvers": ["author", "admins"]}}),
                "review.approvers",
            ),
            (json!({"v": 2}), "v"),
            (
                json!({"v": 1, "mode": "review", "autoMerge": true}),
                "autoMerge",
            ),
        ] {
            assert_eq!(parse(&bad).expect_err("invalid").field, field, "{bad}");
        }
    }

    #[test]
    fn a_reviewer_role_approval_satisfies_but_the_author_alone_does_not() {
        let policy =
            parse(&json!({"v": 1, "review": {"approvers": ["role:reviewer"]}})).expect("policy");
        let author = Candidate {
            principal: "a".into(),
            role: Some(Role::Contributor),
            is_author: true,
        };
        let reviewer = Candidate {
            principal: "r".into(),
            role: Some(Role::Reviewer),
            is_author: false,
        };
        assert!(policy
            .satisfied_by(std::slice::from_ref(&author))
            .is_empty());
        assert_eq!(
            policy.satisfied_by(&[author, reviewer]),
            vec!["r".to_string()]
        );
    }
}
