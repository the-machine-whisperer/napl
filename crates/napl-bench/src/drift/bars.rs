use crate::summary::Status;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub k: u64,
    pub n: u64,
}

impl Plan {
    pub fn to_json(self) -> Value {
        json!({"k": self.k, "n": self.n})
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Miss(String),
    Undecided(&'static str, String),
}

pub struct Judged {
    pub name: &'static str,
    pub verdict: Verdict,
}

pub struct Outcome {
    pub status: Status,
    pub reason: Option<String>,
    pub bars: Value,
    pub undecided: Vec<String>,
}

pub fn rate_at_least(name: &str, hits: u64, n: u64, plan: Plan) -> Verdict {
    if n == 0 {
        return Verdict::Miss(format!("{name}: nothing to judge"));
    }
    if u128::from(hits) * u128::from(plan.n) >= u128::from(plan.k) * u128::from(n) {
        Verdict::Pass
    } else {
        Verdict::Miss(format!(
            "{name}: {hits} of {n} is below {} of {}",
            plan.k, plan.n
        ))
    }
}

fn same_n(name: &str, n: u64, plan: Plan) -> Option<Verdict> {
    (n != plan.n).then(|| {
        Verdict::Undecided(
            "n-mismatch",
            format!("{name}: n is {n}, the planning n is {}", plan.n),
        )
    })
}

pub fn count_at_least(name: &str, hits: u64, n: u64, plan: Plan) -> Verdict {
    same_n(name, n, plan).unwrap_or_else(|| {
        if hits >= plan.k {
            Verdict::Pass
        } else {
            Verdict::Miss(format!(
                "{name}: {hits} of {n} is below {} of {}",
                plan.k, plan.n
            ))
        }
    })
}

pub fn count_at_most(name: &str, hits: u64, n: u64, plan: Plan) -> Verdict {
    same_n(name, n, plan).unwrap_or_else(|| {
        if hits <= plan.k {
            Verdict::Pass
        } else {
            Verdict::Miss(format!(
                "{name}: {hits} of {n} is above {} of {}",
                plan.k, plan.n
            ))
        }
    })
}

pub fn value_at_most(name: &str, value: u64, max: u64) -> Verdict {
    if value <= max {
        Verdict::Pass
    } else {
        Verdict::Miss(format!("{name}: {value} is above {max}"))
    }
}

fn bar_states(judged: &[Judged]) -> Value {
    let states: serde_json::Map<String, Value> = judged
        .iter()
        .map(|bar| {
            let state = match bar.verdict {
                Verdict::Pass => "pass",
                Verdict::Miss(_) => "miss",
                Verdict::Undecided(_, _) => "undecided",
            };
            (bar.name.to_string(), Value::from(state))
        })
        .collect();
    Value::Object(states)
}

pub fn decide(judged: &[Judged]) -> Outcome {
    let bars = bar_states(judged);
    let misses: Vec<String> = judged
        .iter()
        .filter_map(|bar| match &bar.verdict {
            Verdict::Miss(detail) => Some(detail.clone()),
            _ => None,
        })
        .collect();
    let undecided: Vec<(&'static str, String)> = judged
        .iter()
        .filter_map(|bar| match &bar.verdict {
            Verdict::Undecided(reason, detail) => Some((*reason, detail.clone())),
            _ => None,
        })
        .collect();
    let details: Vec<String> = undecided.iter().map(|(_, detail)| detail.clone()).collect();
    if !misses.is_empty() {
        return Outcome {
            status: Status::Fail,
            reason: Some(misses.join("; ")),
            bars,
            undecided: details,
        };
    }
    let reason = undecided
        .iter()
        .find(|(reason, _)| *reason == "n-mismatch")
        .or_else(|| undecided.first())
        .map(|(reason, _)| (*reason).to_string());
    Outcome {
        status: if reason.is_some() {
            Status::CannotDecide
        } else {
            Status::Pass
        },
        reason,
        bars,
        undecided: details,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(verdicts: Vec<Verdict>) -> Vec<Judged> {
        verdicts
            .into_iter()
            .map(|verdict| Judged {
                name: "bar",
                verdict,
            })
            .collect()
    }

    #[test]
    fn a_rate_bar_scales_the_planning_count_to_the_observed_n() {
        let plan = Plan { k: 2231, n: 2500 };
        assert_eq!(rate_at_least("recall", 2279, 2279, plan), Verdict::Pass);
        assert_eq!(rate_at_least("recall", 2034, 2279, plan), Verdict::Pass);
        assert!(matches!(
            rate_at_least("recall", 2033, 2279, plan),
            Verdict::Miss(_)
        ));
        assert!(matches!(
            rate_at_least("recall", 0, 2279, plan),
            Verdict::Miss(_)
        ));
        assert!(matches!(
            rate_at_least("recall", 0, 0, plan),
            Verdict::Miss(_)
        ));
        assert_eq!(rate_at_least("recall", 2231, 2500, plan), Verdict::Pass);
        assert!(matches!(
            rate_at_least("recall", 2230, 2500, plan),
            Verdict::Miss(_)
        ));
    }

    #[test]
    fn an_exact_count_bar_refuses_any_other_n() {
        let plan = Plan { k: 19, n: 30 };
        assert_eq!(count_at_least("precision", 19, 30, plan), Verdict::Pass);
        assert!(matches!(
            count_at_least("precision", 18, 30, plan),
            Verdict::Miss(_)
        ));
        assert!(matches!(
            count_at_least("precision", 25, 29, plan),
            Verdict::Undecided("n-mismatch", _)
        ));
        let upper = Plan { k: 25, n: 100 };
        assert_eq!(count_at_most("unclear", 25, 100, upper), Verdict::Pass);
        assert!(matches!(
            count_at_most("unclear", 26, 100, upper),
            Verdict::Miss(_)
        ));
        assert!(matches!(
            count_at_most("unclear", 1, 99, upper),
            Verdict::Undecided("n-mismatch", _)
        ));
    }

    #[test]
    fn a_miss_outranks_an_undecided_bar() {
        let outcome = decide(&judged(vec![
            Verdict::Pass,
            Verdict::Undecided("clones-absent", "a".to_string()),
            Verdict::Miss("b".to_string()),
        ]));
        assert_eq!(outcome.status, Status::Fail);
        assert_eq!(outcome.reason.as_deref(), Some("b"));
    }

    #[test]
    fn an_undecided_bar_is_never_a_pass() {
        let outcome = decide(&judged(vec![
            Verdict::Pass,
            Verdict::Undecided("clones-absent", "a".to_string()),
        ]));
        assert_eq!(outcome.status, Status::CannotDecide);
        assert_eq!(outcome.reason.as_deref(), Some("clones-absent"));
    }

    #[test]
    fn n_mismatch_is_named_before_any_other_undecided_reason() {
        let outcome = decide(&judged(vec![
            Verdict::Undecided("clones-absent", "a".to_string()),
            Verdict::Undecided("n-mismatch", "b".to_string()),
        ]));
        assert_eq!(outcome.reason.as_deref(), Some("n-mismatch"));
    }

    #[test]
    fn all_bars_passing_is_a_pass() {
        let outcome = decide(&judged(vec![Verdict::Pass, Verdict::Pass]));
        assert_eq!(outcome.status, Status::Pass);
        assert_eq!(outcome.reason, None);
    }

    #[test]
    fn the_p95_bar_is_inclusive() {
        assert_eq!(value_at_most("bytes", 32768, 32768), Verdict::Pass);
        assert!(matches!(
            value_at_most("bytes", 32769, 32768),
            Verdict::Miss(_)
        ));
    }
}
