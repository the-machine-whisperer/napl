use serde_json::Value;

pub const CANARY: &str = "zqcanary";
pub const PROJECT: &str = "bench-project";

const HARNESSES: [&str; 5] = ["claude-code", "codex", "cursor", "copilot", "generic"];
const PROPOSAL_OUTCOMES: [&str; 4] = ["invalid", "proposed", "landed", "conflict"];
const ATTEMPTS: [&str; 4] = ["1", "2", "3+", "never"];
const DISPOSITIONS: [&str; 7] = [
    "captured",
    "amended",
    "no-spec-change",
    "transient",
    "deferred",
    "abandoned",
    "other",
];
const GAP_TYPES: [&str; 19] = [
    "torn-tail",
    "corrupt-record",
    "empty-segment",
    "hook-incomplete",
    "unreadable-segment",
    "no-hook-events",
    "version-skew",
    "payload-too-large",
    "malformed-payload",
    "hook-response-failed",
    "unattributed-change",
    "hooks-missing",
    "snapshot-too-large",
    "snapshot-failed",
    "gate-bypassed",
    "draft-expired",
    "prompt-expired",
    "checkout-gone",
    "other",
];
const DECISION_OUTCOMES: [&str; 9] = [
    "approved",
    "rejected",
    "edited",
    "update-spec",
    "update-code",
    "accept-divergence",
    "resolved",
    "answered",
    "other",
];
const REVISIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "other"];
const EDGES: [u64; 11] = [
    1_000, 2_000, 5_000, 10_000, 15_000, 20_000, 30_000, 45_000, 60_000, 120_000, 300_000,
];
const HISTOGRAM: &str = "decisions/durationMsHistogram";
const STRINGS: [&str; 4] = ["project", "week", "napl", "activePrincipals"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Fields,
    FreeText,
    Canary,
    Principal,
    Value,
}

#[derive(Debug)]
pub struct Violation {
    pub kind: Kind,
    pub text: String,
}

fn violation(kind: Kind, text: String) -> Violation {
    Violation { kind, text }
}

pub fn field_set() -> Vec<String> {
    let mut fields: Vec<String> = ["v", "sessions", HISTOGRAM]
        .iter()
        .chain(STRINGS.iter())
        .map(|name| name.to_string())
        .collect();
    let mut group = |prefix: &str, keys: &[&str]| {
        fields.extend(keys.iter().map(|key| format!("{prefix}/{key}")));
    };
    group("proposals/byOutcome", &PROPOSAL_OUTCOMES);
    group("proposals/byAttempt", &ATTEMPTS);
    group("captureGaps/byType", &GAP_TYPES);
    group("decisions/byOutcome", &DECISION_OUTCOMES);
    group("mcpSessions/byRevision", &REVISIONS);
    for harness in HARNESSES {
        group(&format!("dispositions/byHarness/{harness}"), &DISPOSITIONS);
    }
    fields.sort();
    fields
}

fn leaves<'a>(path: &str, value: &'a Value, found: &mut Vec<(String, &'a Value)>) {
    match value {
        Value::Object(members) if !members.is_empty() => {
            for (key, member) in members {
                let inner = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}/{key}")
                };
                leaves(&inner, member, found);
            }
        }
        _ => found.push((path.to_string(), value)),
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn closed_string(path: &str, text: &str) -> bool {
    match path {
        "project" => text == PROJECT || text == "unlinked",
        "week" => text.split_once("-W").is_some_and(|(year, week)| {
            year.len() == 4 && week.len() == 2 && digits(year) && digits(week)
        }),
        "napl" => text.split('.').count() == 3 && text.split('.').all(digits),
        "activePrincipals" => text == "lt2",
        _ => false,
    }
}

fn histogram(value: &Value, found: &mut Vec<Violation>) {
    let buckets = value.as_array().map(Vec::as_slice).unwrap_or_default();
    let edges: Vec<&Value> = buckets.iter().map(|bucket| &bucket["leMs"]).collect();
    let exact = edges.len() == EDGES.len() + 1
        && EDGES
            .iter()
            .zip(&edges)
            .all(|(want, got)| got.as_u64() == Some(*want))
        && edges.last().is_some_and(|last| last.is_null());
    let counted = buckets.iter().all(|bucket| {
        bucket.as_object().is_some_and(|members| {
            members.len() == 2 && members.contains_key("leMs") && bucket["count"].is_u64()
        })
    });
    if !exact || !counted {
        found.push(violation(
            Kind::Value,
            format!("{HISTOGRAM} is not the pinned buckets: {value}"),
        ));
    }
}

fn leaf(path: &str, value: &Value, found: &mut Vec<Violation>) {
    if path == HISTOGRAM {
        return histogram(value, found);
    }
    match value {
        Value::String(text) if !closed_string(path, text) => found.push(violation(
            Kind::FreeText,
            format!("{path} holds text: {text:?}"),
        )),
        Value::String(_) => {}
        Value::Number(_) => {
            let low = match path {
                "activePrincipals" => Some(2),
                _ => Some(0),
            };
            if value.as_u64() < low || (path == "v" && value.as_u64() != Some(1)) {
                found.push(violation(Kind::Value, format!("{path} is {value}")));
            }
        }
        other => found.push(violation(Kind::Value, format!("{path} is {other}"))),
    }
}

pub fn check(bytes: &[u8], principals: &[&str]) -> Vec<Violation> {
    let mut found = Vec::new();
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains(CANARY) {
        found.push(violation(
            Kind::Canary,
            "a canary is in the export".to_string(),
        ));
    }
    if text.contains('@') || principals.iter().any(|id| text.contains(id)) {
        found.push(violation(
            Kind::Principal,
            "a principal identifier is in the export".to_string(),
        ));
    }
    let Ok(body) = serde_json::from_slice::<Value>(bytes) else {
        found.push(violation(Kind::Value, "the export is not JSON".to_string()));
        return found;
    };
    let golden = field_set();
    let mut seen = Vec::new();
    leaves("", &body, &mut seen);
    for field in &golden {
        if !seen.iter().any(|(path, _)| path == field) {
            found.push(violation(Kind::Fields, format!("{field} is missing")));
        }
    }
    for (path, value) in seen {
        if golden.binary_search(&path).is_ok() {
            leaf(&path, value, &mut found);
        } else {
            found.push(violation(
                Kind::Fields,
                format!("{path} is not in the golden set"),
            ));
        }
    }
    found
}

pub fn reported(bytes: &[u8], principals: &[&str]) -> Result<(), String> {
    let body: Value = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let planted: [(Kind, &str, Value); 3] = [
        (Kind::Fields, "extra", Value::from(0)),
        (
            Kind::Canary,
            "project",
            Value::from(format!("{CANARY}-control")),
        ),
        (
            Kind::Principal,
            "project",
            Value::from("control@bench.invalid"),
        ),
    ];
    for (kind, key, value) in planted {
        let mut altered = body.clone();
        altered[key] = value;
        let found = check(altered.to_string().as_bytes(), principals);
        if !found.iter().any(|one| one.kind == kind) {
            return Err(format!(
                "control-unflagged: a planted {kind:?} fault passed"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn sample() -> Value {
    let mut body = serde_json::json!({});
    for field in field_set() {
        let pointer = field.split('/').collect::<Vec<&str>>();
        let mut at = &mut body;
        for part in pointer {
            at = &mut at[part];
        }
        *at = Value::from(0);
    }
    body["v"] = Value::from(1);
    body["project"] = Value::from(PROJECT);
    body["week"] = Value::from("2026-W53");
    body["napl"] = Value::from("0.1.0");
    body["activePrincipals"] = Value::from("lt2");
    body["decisions"]["durationMsHistogram"] = EDGES
        .iter()
        .map(|edge| serde_json::json!({"leMs": edge, "count": 0}))
        .chain([serde_json::json!({"leMs": null, "count": 0})])
        .collect();
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEV: &str = "dev-one";

    fn kinds(body: &Value) -> Vec<Kind> {
        check(body.to_string().as_bytes(), &[DEV])
            .iter()
            .map(|found| found.kind)
            .collect()
    }

    #[test]
    fn the_golden_export_passes_and_holds_the_pinned_parts() {
        assert!(kinds(&sample()).is_empty(), "{:?}", kinds(&sample()));
        assert!(field_set().contains(&"mcpSessions/byRevision/2026-07-28".to_string()));
        assert!(EDGES.contains(&30_000));
        let mut two = sample();
        two["activePrincipals"] = json!(2);
        assert!(kinds(&two).is_empty());
        two["activePrincipals"] = json!(1);
        assert_eq!(kinds(&two), [Kind::Value]);
    }

    #[test]
    fn a_file_with_one_more_field_fails() {
        let mut body = sample();
        body["decisions"]["byPrincipal"] = json!({"x": 1});
        assert_eq!(kinds(&body), [Kind::Fields]);
    }

    #[test]
    fn a_file_with_a_canary_fails() {
        let mut body = sample();
        body["project"] = json!("ZQCanary-module");
        assert_eq!(kinds(&body), [Kind::Canary, Kind::FreeText]);
    }

    #[test]
    fn a_file_with_a_principal_fails() {
        let mut body = sample();
        body["project"] = json!(DEV);
        assert_eq!(kinds(&body), [Kind::Principal, Kind::FreeText]);
    }

    #[test]
    fn a_missing_field_or_edge_fails_and_the_control_is_reported() {
        let mut body = sample();
        body["mcpSessions"] = json!({"byRevision": {}});
        assert!(kinds(&body).contains(&Kind::Fields));
        let mut edges = sample();
        edges["decisions"]["durationMsHistogram"][6]["leMs"] = json!(31_000);
        assert_eq!(kinds(&edges), [Kind::Value]);
        assert_eq!(reported(sample().to_string().as_bytes(), &[DEV]), Ok(()));
    }
}
