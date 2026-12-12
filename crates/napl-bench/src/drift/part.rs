use crate::summary::{Status, Summary, Sut};
use serde_json::{Map, Value};

pub struct Part {
    pub name: &'static str,
    pub status: Status,
    pub reason: Option<String>,
    pub metrics: Value,
    pub thresholds: Value,
    pub bin: Option<String>,
}

impl Part {
    pub fn cannot_decide(name: &'static str, reason: &str, metrics: Value) -> Part {
        Part {
            name,
            status: Status::CannotDecide,
            reason: Some(reason.to_string()),
            metrics,
            thresholds: Value::Object(Map::new()),
            bin: None,
        }
    }
}

fn worst(parts: &[Part]) -> Status {
    if parts.iter().any(|part| part.status == Status::Fail) {
        Status::Fail
    } else if parts.iter().any(|part| part.status == Status::CannotDecide) {
        Status::CannotDecide
    } else {
        Status::Pass
    }
}

fn reason_of(parts: &[Part], status: Status) -> Option<String> {
    if status == Status::Pass {
        return None;
    }
    let reasons: Vec<String> = parts
        .iter()
        .filter(|part| part.status == status)
        .map(|part| {
            let reason = part.reason.clone().unwrap_or_default();
            if parts.len() == 1 {
                reason
            } else {
                format!("{}: {reason}", part.name)
            }
        })
        .collect();
    Some(reasons.join("; "))
}

pub fn merge(parts: Vec<Part>, seed: Option<u64>) -> Summary {
    let status = worst(&parts);
    let reason = reason_of(&parts, status);
    let mut metrics = Map::new();
    let mut thresholds = Map::new();
    for part in &parts {
        metrics.insert(part.name.to_string(), part.metrics.clone());
        if part
            .thresholds
            .as_object()
            .is_some_and(|bars| !bars.is_empty())
        {
            thresholds.insert(part.name.to_string(), part.thresholds.clone());
        }
    }
    Summary {
        rig: "V-27".to_string(),
        status,
        reason,
        metrics,
        thresholds,
        sut: Sut {
            bin: parts.iter().find_map(|part| part.bin.clone()),
            rev: None,
        },
        seed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn part(name: &'static str, status: Status, reason: Option<&str>) -> Part {
        Part {
            name,
            status,
            reason: reason.map(str::to_string),
            metrics: json!({"x": 1}),
            thresholds: json!({"bar": {"k": 1, "n": 2}}),
            bin: None,
        }
    }

    #[test]
    fn a_single_part_keeps_its_bare_reason() {
        let summary = merge(
            vec![part("s05", Status::CannotDecide, Some("n-mismatch"))],
            Some(7),
        );
        assert_eq!(summary.status, Status::CannotDecide);
        assert_eq!(summary.reason.as_deref(), Some("n-mismatch"));
        assert_eq!(summary.seed, Some(7));
        assert_eq!(summary.rig, "V-27");
    }

    #[test]
    fn two_parts_name_their_reasons_and_a_fail_outranks_undecided() {
        let summary = merge(
            vec![
                part("s05", Status::CannotDecide, Some("clones-absent")),
                part("s06", Status::Fail, Some("agreement 70 of 100")),
            ],
            None,
        );
        assert_eq!(summary.status, Status::Fail);
        assert_eq!(summary.reason.as_deref(), Some("s06: agreement 70 of 100"));
        assert!(summary.metrics.contains_key("s05") && summary.metrics.contains_key("s06"));
    }

    #[test]
    fn two_passing_parts_pass_without_a_reason() {
        let summary = merge(
            vec![
                part("s05", Status::Pass, None),
                part("s06", Status::Pass, None),
            ],
            None,
        );
        assert_eq!(summary.status, Status::Pass);
        assert_eq!(summary.reason, None);
        assert_eq!(summary.thresholds.len(), 2);
    }

    #[test]
    fn empty_thresholds_are_left_out() {
        let mut quiet = part("s05", Status::CannotDecide, Some("sut-absent"));
        quiet.thresholds = json!({});
        let summary = merge(vec![quiet], None);
        assert!(summary.thresholds.is_empty());
    }
}
