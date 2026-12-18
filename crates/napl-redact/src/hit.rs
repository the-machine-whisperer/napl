#![cfg(feature = "proto")]

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    High,
    Medium,
    Pii,
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Tier::High => "high",
            Tier::Medium => "medium",
            Tier::Pii => "pii",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub tier: Tier,
    pub rule: &'static str,
}

const FALLBACK_RULES: &[&str] = &["high-entropy-string"];

fn precedence(hit: &Hit) -> (Tier, bool, &'static str) {
    (hit.tier, FALLBACK_RULES.contains(&hit.rule), hit.rule)
}

fn slot(tier: Tier) -> usize {
    match tier {
        Tier::High => 0,
        Tier::Medium => 1,
        Tier::Pii => 2,
    }
}

pub fn settle(mut hits: Vec<Hit>) -> Vec<Hit> {
    hits.sort_by(|left, right| {
        left.start
            .cmp(&right.start)
            .then(right.end.cmp(&left.end))
            .then_with(|| precedence(left).cmp(&precedence(right)))
    });
    hits.dedup();
    let mut reach: [Option<usize>; 3] = [None; 3];
    let mut kept = Vec::new();
    for hit in hits {
        let own = slot(hit.tier);
        let covered = reach[..=own].iter().flatten().any(|end| *end >= hit.end);
        reach[own] = Some(reach[own].map_or(hit.end, |end| end.max(hit.end)));
        if !covered {
            kept.push(hit);
        }
    }
    kept.sort();
    kept
}

pub fn blocks(hits: &[Hit]) -> bool {
    hits.iter().any(|hit| hit.tier == Tier::High)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(start: usize, end: usize, tier: Tier, rule: &'static str) -> Hit {
        Hit {
            start,
            end,
            tier,
            rule,
        }
    }

    fn dominates(winner: &Hit, loser: &Hit) -> bool {
        let contains = winner.start <= loser.start && loser.end <= winner.end;
        let same_span = winner.start == loser.start && winner.end == loser.end;
        contains
            && winner.tier <= loser.tier
            && (!same_span || precedence(winner) < precedence(loser))
    }

    fn quadratic_reference(mut hits: Vec<Hit>) -> Vec<Hit> {
        hits.sort();
        hits.dedup();
        let kept: Vec<bool> = hits
            .iter()
            .map(|hit| !hits.iter().any(|other| dominates(other, hit)))
            .collect();
        hits.into_iter()
            .zip(kept)
            .filter_map(|(hit, keep)| keep.then_some(hit))
            .collect()
    }

    #[test]
    fn the_sweep_agrees_with_the_pairwise_definition_on_many_random_hit_sets() {
        const RULES: [&str; 4] = ["a", "b", "high-entropy-string", "z"];
        const TIERS: [Tier; 3] = [Tier::High, Tier::Medium, Tier::Pii];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % u64::try_from(bound).unwrap()).unwrap()
        };
        for _ in 0..400 {
            let hits: Vec<Hit> = (0..next(30))
                .map(|_| {
                    let start = next(20);
                    hit(start, start + 1 + next(12), TIERS[next(3)], RULES[next(4)])
                })
                .collect();
            assert_eq!(
                settle(hits.clone()),
                quadratic_reference(hits.clone()),
                "{hits:?}"
            );
        }
    }

    #[test]
    fn a_hit_inside_a_stronger_hit_is_dropped() {
        let settled = settle(vec![
            hit(4, 9, Tier::Pii, "email"),
            hit(0, 20, Tier::High, "database-url"),
            hit(2, 6, Tier::Medium, "credential-assignment"),
        ]);
        assert_eq!(settled, vec![hit(0, 20, Tier::High, "database-url")]);
    }

    #[test]
    fn a_stronger_hit_inside_a_weaker_one_stays() {
        let settled = settle(vec![
            hit(0, 30, Tier::Pii, "email"),
            hit(5, 12, Tier::High, "jwt"),
        ]);
        assert_eq!(settled.len(), 2);
    }

    #[test]
    fn equal_spans_keep_the_stronger_tier_then_the_first_rule_name() {
        let settled = settle(vec![
            hit(0, 8, Tier::Pii, "phone-us"),
            hit(0, 8, Tier::Medium, "zeta"),
            hit(0, 8, Tier::Medium, "alpha"),
        ]);
        assert_eq!(settled, vec![hit(0, 8, Tier::Medium, "alpha")]);
    }

    #[test]
    fn a_labelled_rule_beats_the_fallback_entropy_rule_on_the_same_span() {
        let settled = settle(vec![
            hit(0, 40, Tier::Medium, "high-entropy-string"),
            hit(0, 40, Tier::Medium, "npm-access-token-unchecked"),
        ]);
        assert_eq!(
            settled,
            vec![hit(0, 40, Tier::Medium, "npm-access-token-unchecked")]
        );
    }

    #[test]
    fn overlapping_hits_that_do_not_nest_both_stay_and_blocks_reads_the_high_tier() {
        let settled = settle(vec![
            hit(0, 10, Tier::Medium, "a"),
            hit(5, 15, Tier::High, "b"),
        ]);
        assert_eq!(settled.len(), 2);
        assert!(blocks(&settled));
        assert!(!blocks(&settled[..1]));
    }
}
