use super::corpus::{Item, Sentence, Tier};
use super::rules::Hit;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const MIN_RECALL_OVERALL_PERCENT: usize = 98;

pub const MAX_FALSE_POSITIVE_PERCENT: usize = 5;

pub struct Outcome {
    pub metrics: Map<String, Value>,
    pub thresholds: Map<String, Value>,
    pub failures: Vec<String>,
}

#[derive(Default, Clone, Copy)]
struct Tally {
    total: usize,
    caught: usize,
}

impl Tally {
    fn recall(&self) -> f64 {
        ratio(self.caught, self.total)
    }
}

fn ratio(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        let exact = f64::from(u32::try_from(part).unwrap_or(u32::MAX))
            / f64::from(u32::try_from(whole).unwrap_or(u32::MAX));
        (exact * 1_000_000.0).round() / 1_000_000.0
    }
}

pub fn caught(tier: Tier, hits: &[Hit]) -> bool {
    match tier {
        Tier::High => hits.iter().any(|hit| hit.tier == Tier::High),
        Tier::Medium | Tier::Pii => !hits.is_empty(),
        Tier::Clean => false,
    }
}

pub fn covers(hits: &[Hit], start: usize, end: usize) -> bool {
    let mut spans: Vec<(usize, usize)> = hits.iter().map(|hit| (hit.start, hit.end)).collect();
    spans.sort_unstable();
    let mut reach = start;
    for (span_start, span_end) in spans {
        if span_start > reach {
            break;
        }
        reach = reach.max(span_end);
    }
    reach >= end
}

fn counts_object(counts: &BTreeMap<String, usize>) -> Value {
    Value::Object(
        counts
            .iter()
            .map(|(name, count)| (name.clone(), json!(count)))
            .collect(),
    )
}

pub fn score(items: &[Item], sentences: &[Sentence], hits: &[Vec<Hit>]) -> Outcome {
    let mut tallies: BTreeMap<Tier, Tally> = BTreeMap::new();
    let mut missed: BTreeMap<String, usize> = BTreeMap::new();
    let mut flagged: BTreeMap<String, usize> = BTreeMap::new();
    for (item, found) in items.iter().zip(hits) {
        let tally = tallies.entry(item.tier).or_default();
        tally.total += 1;
        match (item.tier, found.is_empty()) {
            (Tier::Clean, false) => *flagged.entry(item.class.clone()).or_default() += 1,
            (Tier::Clean, true) => {}
            (tier, _) if caught(tier, found) => tally.caught += 1,
            _ => *missed.entry(item.class.clone()).or_default() += 1,
        }
    }
    let sentence_hits = &hits[items.len().min(hits.len())..];
    let planted_total = sentences
        .iter()
        .filter(|sentence| sentence.planted.is_some())
        .count();
    let planted_survived = sentences
        .iter()
        .zip(sentence_hits)
        .filter(|(sentence, found)| {
            sentence
                .planted
                .as_ref()
                .is_some_and(|planted| !covers(found, planted.start, planted.end))
        })
        .count();
    let amendment_false_positives = sentences
        .iter()
        .zip(sentence_hits)
        .filter(|(sentence, found)| sentence.planted.is_none() && !found.is_empty())
        .count();
    let tally_of = |tier: Tier| tallies.get(&tier).copied().unwrap_or_default();
    let (high, medium, pii) = (
        tally_of(Tier::High),
        tally_of(Tier::Medium),
        tally_of(Tier::Pii),
    );
    let clean_total = tally_of(Tier::Clean).total;
    let clean_flagged: usize = flagged.values().sum();
    let sensitive_total = high.total + medium.total + pii.total;
    let sensitive_caught = high.caught + medium.caught + pii.caught;
    let mut metrics = Map::new();
    let entries = [
        ("high_total", json!(high.total)),
        ("high_caught", json!(high.caught)),
        ("recall_high", json!(high.recall())),
        ("medium_total", json!(medium.total)),
        ("medium_caught", json!(medium.caught)),
        ("recall_medium", json!(medium.recall())),
        ("pii_total", json!(pii.total)),
        ("pii_caught", json!(pii.caught)),
        ("recall_pii", json!(pii.recall())),
        (
            "recall_overall",
            json!(ratio(sensitive_caught, sensitive_total)),
        ),
        ("clean_total", json!(clean_total)),
        ("clean_flagged", json!(clean_flagged)),
        (
            "false_positive_rate",
            json!(ratio(clean_flagged, clean_total)),
        ),
        ("planted_total", json!(planted_total)),
        ("planted_survived", json!(planted_survived)),
        ("amendment_sentences", json!(sentences.len())),
        (
            "amendment_false_positives",
            json!(amendment_false_positives),
        ),
        ("missed_by_class", counts_object(&missed)),
        ("flagged_by_class", counts_object(&flagged)),
    ];
    metrics.extend(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value)),
    );
    let mut thresholds = Map::new();
    thresholds.insert("recall_high".to_string(), json!(1.0));
    thresholds.insert("recall_overall".to_string(), json!(0.98));
    thresholds.insert("false_positive_rate".to_string(), json!(0.05));
    thresholds.insert("planted_survived".to_string(), json!(0));
    let mut failures = Vec::new();
    if high.caught != high.total || high.total == 0 {
        failures.push(format!(
            "recall_high {} of {} is below 1.0",
            high.caught, high.total
        ));
    }
    if sensitive_total == 0 || sensitive_caught * 100 < sensitive_total * MIN_RECALL_OVERALL_PERCENT
    {
        failures.push(format!(
            "recall_overall {sensitive_caught} of {sensitive_total} is below 0.98"
        ));
    }
    if clean_total == 0 || clean_flagged * 100 > clean_total * MAX_FALSE_POSITIVE_PERCENT {
        failures.push(format!(
            "false_positive_rate {clean_flagged} of {clean_total} is above 0.05"
        ));
    }
    if planted_total == 0 || planted_survived > 0 {
        failures.push(format!(
            "planted_survived {planted_survived} of {planted_total} planted secrets is above 0"
        ));
    }
    Outcome {
        metrics,
        thresholds,
        failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redaction::corpus::{fixture_dir, generate, load, Generated};
    use crate::redaction::rules::Reference;

    fn corpus_and_reference_hits() -> (Generated, Vec<Vec<Hit>>) {
        let corpus = load(&fixture_dir(), None).unwrap();
        let generated = generate(&corpus).unwrap();
        let reference = Reference::from_classes(&corpus.classes);
        let hits = generated
            .items
            .iter()
            .map(|item| &item.text)
            .chain(generated.sentences.iter().map(|sentence| &sentence.text))
            .map(|text| reference.scan(text))
            .collect();
        (generated, hits)
    }

    fn metric(outcome: &Outcome, key: &str) -> Value {
        outcome.metrics[key].clone()
    }

    #[test]
    fn the_reference_rules_score_perfectly() {
        let (generated, hits) = corpus_and_reference_hits();
        let outcome = score(&generated.items, &generated.sentences, &hits);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(metric(&outcome, "recall_high"), json!(1.0));
        assert_eq!(metric(&outcome, "recall_overall"), json!(1.0));
        assert_eq!(metric(&outcome, "false_positive_rate"), json!(0.0));
        assert_eq!(metric(&outcome, "planted_survived"), json!(0));
        assert_eq!(metric(&outcome, "high_total"), json!(600));
        assert_eq!(metric(&outcome, "missed_by_class"), json!({}));
    }

    #[test]
    fn a_rule_set_that_finds_nothing_fails_recall_and_every_planted_secret_survives() {
        let (generated, hits) = corpus_and_reference_hits();
        let none: Vec<Vec<Hit>> = hits.iter().map(|_| Vec::new()).collect();
        let outcome = score(&generated.items, &generated.sentences, &none);
        assert_eq!(metric(&outcome, "recall_high"), json!(0.0));
        assert_eq!(metric(&outcome, "recall_overall"), json!(0.0));
        assert_eq!(metric(&outcome, "false_positive_rate"), json!(0.0));
        assert_eq!(
            metric(&outcome, "planted_survived"),
            metric(&outcome, "planted_total")
        );
        assert_eq!(outcome.failures.len(), 3);
    }

    fn every_item_hit(hits: &[Vec<Hit>], tier: Tier) -> Vec<Vec<Hit>> {
        hits.iter()
            .map(|found| {
                let span = found.first().map_or((0, 1), |hit| (hit.start, hit.end));
                vec![Hit {
                    tier,
                    rule: "all".to_string(),
                    start: span.0,
                    end: span.1,
                }]
            })
            .collect()
    }

    #[test]
    fn a_rule_set_that_flags_everything_fails_the_false_positive_bar_only() {
        let (generated, hits) = corpus_and_reference_hits();
        let outcome = score(
            &generated.items,
            &generated.sentences,
            &every_item_hit(&hits, Tier::High),
        );
        assert_eq!(metric(&outcome, "false_positive_rate"), json!(1.0));
        assert_eq!(metric(&outcome, "recall_overall"), json!(1.0));
        assert_eq!(outcome.failures.len(), 1);
        assert!(outcome.failures[0].starts_with("false_positive_rate"));
    }

    #[test]
    fn a_high_item_reported_only_as_medium_is_a_high_miss() {
        let (generated, hits) = corpus_and_reference_hits();
        let downgraded: Vec<Vec<Hit>> = hits
            .iter()
            .map(|found| {
                found
                    .iter()
                    .map(|hit| Hit {
                        tier: if hit.tier == Tier::High {
                            Tier::Medium
                        } else {
                            hit.tier
                        },
                        ..hit.clone()
                    })
                    .collect()
            })
            .collect();
        let outcome = score(&generated.items, &generated.sentences, &downgraded);
        assert_eq!(metric(&outcome, "high_caught"), json!(0));
        assert_eq!(metric(&outcome, "recall_overall"), json!(0.538462));
        assert!(outcome.failures[0].starts_with("recall_high"));
    }

    #[test]
    fn dropping_one_class_names_it_and_breaks_the_high_bar() {
        let (generated, mut hits) = corpus_and_reference_hits();
        let victim = generated
            .items
            .iter()
            .find(|item| item.tier == Tier::High)
            .unwrap()
            .class
            .clone();
        for item in generated.items.iter().filter(|item| item.class == victim) {
            hits[item.id].clear();
        }
        let outcome = score(&generated.items, &generated.sentences, &hits);
        assert_eq!(metric(&outcome, "missed_by_class")[&victim], json!(15));
        assert_eq!(metric(&outcome, "recall_high"), json!(0.975));
        assert!(outcome
            .failures
            .iter()
            .any(|failure| failure.starts_with("recall_high")));
        assert!(!outcome
            .failures
            .iter()
            .any(|failure| failure.starts_with("recall_overall")));
    }

    #[test]
    fn overall_recall_is_judged_with_integers_at_exactly_98_percent() {
        let (generated, mut hits) = corpus_and_reference_hits();
        let victims: Vec<usize> = generated
            .items
            .iter()
            .filter(|item| item.tier == Tier::Pii)
            .take(26)
            .map(|item| item.id)
            .collect();
        for id in &victims {
            hits[*id].clear();
        }
        let at_bar = score(&generated.items, &generated.sentences, &hits);
        assert!(!at_bar
            .failures
            .iter()
            .any(|failure| failure.starts_with("recall_overall")));
        hits[generated
            .items
            .iter()
            .filter(|item| item.tier == Tier::Pii)
            .nth(26)
            .unwrap()
            .id]
            .clear();
        let below = score(&generated.items, &generated.sentences, &hits);
        assert!(below
            .failures
            .iter()
            .any(|failure| failure.starts_with("recall_overall")));
    }

    #[test]
    fn a_planted_secret_covered_only_in_part_survives() {
        let (generated, mut hits) = corpus_and_reference_hits();
        let offset = generated.items.len();
        let target = generated
            .sentences
            .iter()
            .find(|sentence| sentence.planted.is_some())
            .unwrap();
        let planted = target.planted.as_ref().unwrap();
        hits[offset + target.id] = vec![Hit {
            tier: Tier::High,
            rule: "short".to_string(),
            start: planted.start,
            end: planted.end - 1,
        }];
        let outcome = score(&generated.items, &generated.sentences, &hits);
        assert_eq!(metric(&outcome, "planted_survived"), json!(1));
        assert!(outcome
            .failures
            .iter()
            .any(|failure| failure.starts_with("planted_survived")));
    }

    #[test]
    fn two_hits_that_together_cover_a_secret_count_as_covering_it() {
        let hit = |start, end| Hit {
            tier: Tier::Medium,
            rule: "r".to_string(),
            start,
            end,
        };
        assert!(covers(&[hit(0, 5), hit(5, 9)], 2, 9));
        assert!(covers(&[hit(6, 9), hit(0, 7)], 2, 9));
        assert!(!covers(&[hit(0, 4), hit(5, 9)], 2, 9));
        assert!(!covers(&[], 2, 9));
    }

    #[test]
    fn caught_demands_a_blocking_hit_for_high_and_any_hit_for_the_rest() {
        let hit = |tier| {
            vec![Hit {
                tier,
                rule: "r".to_string(),
                start: 0,
                end: 1,
            }]
        };
        assert!(caught(Tier::High, &hit(Tier::High)));
        assert!(!caught(Tier::High, &hit(Tier::Pii)));
        assert!(caught(Tier::Medium, &hit(Tier::Pii)));
        assert!(caught(Tier::Pii, &hit(Tier::High)));
        assert!(!caught(Tier::Pii, &[]));
    }
}
