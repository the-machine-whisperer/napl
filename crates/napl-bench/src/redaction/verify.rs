use super::corpus::{fingerprint, generate, generate_items, load, Corpus, Generated, Tier};
use super::rules::Reference;
use super::score::{score, Outcome};
use super::template::Template;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

pub const MIN_HIGH: usize = 600;

pub const MIN_MEDIUM: usize = 400;

pub const MIN_PII: usize = 300;

pub const MIN_CLEAN: usize = 700;

pub const MIN_HIGH_CLASSES: usize = 25;

pub const MIN_SENTENCES: usize = 300;

pub const MIN_PLANTED: usize = 30;

pub struct Check {
    pub name: &'static str,
    pub result: Result<String, String>,
}

pub struct Report {
    pub checks: Vec<Check>,
    pub metrics: Map<String, Value>,
    pub seed: Option<u64>,
}

fn tier_counts(generated: &Generated) -> BTreeMap<Tier, usize> {
    let mut counts = BTreeMap::new();
    for item in &generated.items {
        *counts.entry(item.tier).or_insert(0) += 1;
    }
    counts
}

fn high_class_count(corpus: &Corpus) -> usize {
    corpus
        .classes
        .iter()
        .filter(|class| class.tier == Tier::High)
        .count()
}

pub fn floor_failures(corpus: &Corpus, generated: &Generated) -> Vec<String> {
    let counts = tier_counts(generated);
    let mut failures = Vec::new();
    for (tier, minimum) in [
        (Tier::High, MIN_HIGH),
        (Tier::Medium, MIN_MEDIUM),
        (Tier::Pii, MIN_PII),
        (Tier::Clean, MIN_CLEAN),
    ] {
        let have = counts.get(&tier).copied().unwrap_or(0);
        if have < minimum {
            failures.push(format!("{} items {have} below {minimum}", tier.label()));
        }
    }
    let classes = high_class_count(corpus);
    if classes < MIN_HIGH_CLASSES {
        failures.push(format!("high classes {classes} below {MIN_HIGH_CLASSES}"));
    }
    let planted = generated
        .sentences
        .iter()
        .filter(|sentence| sentence.planted.is_some())
        .count();
    if generated.sentences.len() < MIN_SENTENCES || planted < MIN_PLANTED {
        failures.push(format!(
            "amendment sentences {} (planted {planted}) below {MIN_SENTENCES} (planted {MIN_PLANTED})",
            generated.sentences.len()
        ));
    }
    failures
}

fn check_tier_counts(corpus: &Corpus, generated: &Generated) -> Result<String, String> {
    let failures = floor_failures(corpus, generated);
    let declared: usize = corpus.classes.iter().map(|class| class.count).sum();
    if declared != generated.items.len() {
        return Err(format!(
            "declared counts sum to {declared}, generated {}",
            generated.items.len()
        ));
    }
    if failures.is_empty() {
        let counts = tier_counts(generated);
        let count = |tier: Tier| counts.get(&tier).copied().unwrap_or(0);
        Ok(format!(
            "high={} medium={} pii={} clean={} high_classes={} sentences={}",
            count(Tier::High),
            count(Tier::Medium),
            count(Tier::Pii),
            count(Tier::Clean),
            high_class_count(corpus),
            generated.sentences.len()
        ))
    } else {
        Err(failures.join("; "))
    }
}

fn check_unique(generated: &Generated) -> Result<String, String> {
    let texts: HashSet<&str> = generated
        .items
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    if texts.len() == generated.items.len() {
        Ok(format!("{} distinct items", texts.len()))
    } else {
        Err(format!(
            "{} duplicate item texts",
            generated.items.len() - texts.len()
        ))
    }
}

fn check_roundtrip(
    corpus: &Corpus,
    generated: &Generated,
    verified: &mut BTreeMap<&'static str, usize>,
) -> Result<String, String> {
    let by_class: BTreeMap<&str, &Template> = corpus
        .classes
        .iter()
        .map(|class| (class.name.as_str(), &class.template))
        .collect();
    for item in &generated.items {
        let template = by_class
            .get(item.class.as_str())
            .ok_or_else(|| format!("item {} names an unknown class", item.id))?;
        let kinds = template.full_match(&item.text).ok_or_else(|| {
            format!(
                "item {} of class `{}` does not match its own template or fails a checksum",
                item.id, item.class
            )
        })?;
        for kind in kinds {
            *verified.entry(kind).or_insert(0) += 1;
        }
    }
    let missing: Vec<&str> = ["luhn", "iban", "crc32"]
        .into_iter()
        .filter(|kind| !verified.contains_key(kind))
        .collect();
    if missing.is_empty() {
        Ok(format!(
            "all {} items match their template; checksums verified: luhn={} iban={} crc32={}",
            generated.items.len(),
            verified["luhn"],
            verified["iban"],
            verified["crc32"]
        ))
    } else {
        Err(format!(
            "no item exercises the checksum kinds {}",
            missing.join(", ")
        ))
    }
}

fn check_determinism(corpus: &Corpus, generated: &Generated) -> Result<String, String> {
    let first = fingerprint(generated);
    let again = fingerprint(&generate(corpus)?);
    if first != again {
        return Err(format!(
            "the same seed gave different corpora ({first} then {again})"
        ));
    }
    let other_seed = corpus.seed.wrapping_add(1);
    let other_items = generate_items(&corpus.classes, other_seed)?;
    let same_texts = other_items
        .iter()
        .zip(&generated.items)
        .filter(|(left, right)| left.text == right.text)
        .count();
    if same_texts * 20 > generated.items.len() {
        return Err(format!(
            "seed {other_seed} reproduced {same_texts} of {} items",
            generated.items.len()
        ));
    }
    Ok(format!(
        "same seed, same sha256 {first}; seed {other_seed} shares {same_texts} items"
    ))
}

fn check_reference(corpus: &Corpus, generated: &Generated) -> Result<(String, Outcome), String> {
    let reference = Reference::from_classes(&corpus.classes);
    let hits: Vec<_> = generated
        .items
        .iter()
        .map(|item| item.text.as_str())
        .chain(
            generated
                .sentences
                .iter()
                .map(|sentence| sentence.text.as_str()),
        )
        .map(|text| reference.scan(text))
        .collect();
    let outcome = score(&generated.items, &generated.sentences, &hits);
    let perfect = outcome.failures.is_empty()
        && outcome.metrics["false_positive_rate"] == json!(0.0)
        && outcome.metrics["recall_overall"] == json!(1.0)
        && outcome.metrics["amendment_false_positives"] == json!(0);
    if perfect {
        Ok((
            "the exact-template reference scores recall 1.0 in every tier, 0 clean items flagged, 0 planted survive".to_string(),
            outcome,
        ))
    } else {
        Err(format!(
            "the reference rule set is not perfect on its own corpus: {}",
            outcome.failures.join("; ")
        ))
    }
}

fn check_amendments(corpus: &Corpus, generated: &Generated) -> Result<String, String> {
    if !corpus.amendments.substitute {
        return Err(
            "amendments.json does not say it is a substitute for the S-01 sentences".to_string(),
        );
    }
    if corpus.amendments.source_rev.is_empty()
        || corpus
            .amendments
            .sentences
            .iter()
            .any(|sentence| sentence.src.is_empty() || sentence.line == 0)
    {
        return Err("a sentence lacks its source file or line".to_string());
    }
    let mut classes = BTreeSet::new();
    for sentence in &generated.sentences {
        if let Some(planted) = &sentence.planted {
            let occurrences = sentence.text.matches(planted.secret.as_str()).count();
            if occurrences != 1
                || sentence.text.get(planted.start..planted.end) != Some(planted.secret.as_str())
            {
                return Err(format!(
                    "sentence {} does not hold its planted secret exactly once at its span",
                    sentence.id
                ));
            }
            classes.insert(planted.class.as_str());
        }
    }
    let planted = generated
        .sentences
        .iter()
        .filter(|sentence| sentence.planted.is_some())
        .count();
    if classes.len() != planted {
        return Err(format!(
            "{planted} planted secrets span only {} classes",
            classes.len()
        ));
    }
    Ok(format!(
        "{} substitute sentences from rev {}, {planted} planted in {} distinct classes",
        generated.sentences.len(),
        corpus.amendments.source_rev,
        classes.len()
    ))
}

fn check_spec_files(corpus: &Corpus, dir: &Path) -> Result<String, String> {
    let reference = Reference::from_classes(&corpus.classes);
    let entries =
        fs::read_dir(dir).map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
    let mut scanned = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let matches = reference.high_matches(&text);
        if matches > 0 {
            return Err(format!(
                "{} holds {matches} secret-shaped literals",
                path.display()
            ));
        }
        scanned += 1;
    }
    Ok(format!(
        "{scanned} spec files hold 0 literals matching a high-confidence template"
    ))
}

pub fn run_checks(dir: &Path, seed_override: Option<u64>) -> Report {
    let loaded = load(dir, seed_override)
        .and_then(|corpus| generate(&corpus).map(|generated| (corpus, generated)));
    let (corpus, generated) = match loaded {
        Ok(pair) => pair,
        Err(reason) => {
            return Report {
                checks: vec![Check {
                    name: "load-and-generate",
                    result: Err(reason),
                }],
                metrics: Map::new(),
                seed: None,
            };
        }
    };
    let mut verified = BTreeMap::new();
    let roundtrip = check_roundtrip(&corpus, &generated, &mut verified);
    let reference = check_reference(&corpus, &generated);
    let (reference_result, reference_metrics) = match reference {
        Ok((detail, outcome)) => (Ok(detail), Some(outcome.metrics)),
        Err(reason) => (Err(reason), None),
    };
    let checks = vec![
        Check {
            name: "tier-counts",
            result: check_tier_counts(&corpus, &generated),
        },
        Check {
            name: "unique-items",
            result: check_unique(&generated),
        },
        Check {
            name: "template-roundtrip-and-checksums",
            result: roundtrip,
        },
        Check {
            name: "seed-determinism",
            result: check_determinism(&corpus, &generated),
        },
        Check {
            name: "amendments",
            result: check_amendments(&corpus, &generated),
        },
        Check {
            name: "reference-rules-score-perfectly",
            result: reference_result,
        },
        Check {
            name: "spec-files-hold-no-secret-literals",
            result: check_spec_files(&corpus, dir),
        },
    ];
    let counts = tier_counts(&generated);
    let mut metrics = Map::new();
    for tier in [Tier::High, Tier::Medium, Tier::Pii, Tier::Clean] {
        metrics.insert(
            format!("{}_items", tier.label()),
            json!(counts.get(&tier).copied().unwrap_or(0)),
        );
    }
    metrics.insert("classes".to_string(), json!(corpus.classes.len()));
    metrics.insert("high_classes".to_string(), json!(high_class_count(&corpus)));
    metrics.insert(
        "amendment_sentences".to_string(),
        json!(generated.sentences.len()),
    );
    metrics.insert(
        "planted".to_string(),
        json!(generated
            .sentences
            .iter()
            .filter(|sentence| sentence.planted.is_some())
            .count()),
    );
    for kind in ["luhn", "iban", "crc32"] {
        metrics.insert(
            format!("verified_{kind}"),
            json!(verified.get(kind).copied().unwrap_or(0)),
        );
    }
    metrics.insert("corpus_sha256".to_string(), json!(fingerprint(&generated)));
    metrics.insert(
        "checks_passed".to_string(),
        json!(checks.iter().filter(|check| check.result.is_ok()).count()),
    );
    metrics.insert("checks_total".to_string(), json!(checks.len()));
    if let Some(reference_metrics) = reference_metrics {
        metrics.insert(
            "reference_recall_high".to_string(),
            reference_metrics["recall_high"].clone(),
        );
    }
    Report {
        checks,
        metrics,
        seed: Some(corpus.seed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redaction::corpus::fixture_dir;

    #[test]
    fn every_check_passes_on_the_committed_corpus() {
        let report = run_checks(&fixture_dir(), None);
        for check in &report.checks {
            assert!(check.result.is_ok(), "{}: {:?}", check.name, check.result);
        }
        assert_eq!(report.checks.len(), 7);
        assert_eq!(report.metrics["high_items"], json!(600));
        assert_eq!(report.metrics["medium_items"], json!(400));
        assert_eq!(report.metrics["pii_items"], json!(300));
        assert_eq!(report.metrics["clean_items"], json!(700));
        assert_eq!(report.metrics["planted"], json!(30));
        assert!(report.metrics["high_classes"].as_u64().unwrap() >= 25);
    }

    #[test]
    fn the_self_test_also_passes_under_another_seed() {
        let report = run_checks(&fixture_dir(), Some(424_242));
        for check in &report.checks {
            assert!(check.result.is_ok(), "{}: {:?}", check.name, check.result);
        }
    }

    #[test]
    fn a_missing_corpus_fails_the_load_check_instead_of_passing() {
        let report = run_checks(&fixture_dir().join("no-such-dir"), None);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].result.is_err());
    }

    #[test]
    fn a_corpus_without_checksummed_formats_fails_the_roundtrip_check() {
        let classes = crate::redaction::corpus::parse_classes(
            r#"[{"class": "only-hex", "tier": "high", "count": 3, "template": "k{hex:12}"}]"#,
        )
        .unwrap();
        let generated = Generated {
            items: crate::redaction::corpus::generate_items(&classes, 1).unwrap(),
            sentences: Vec::new(),
        };
        let corpus = Corpus {
            classes,
            amendments: crate::redaction::corpus::Amendments {
                substitute: true,
                source_rev: "x".to_string(),
                planted_count: 0,
                sentences: Vec::new(),
            },
            seed: 1,
        };
        let outcome = check_roundtrip(&corpus, &generated, &mut BTreeMap::new());
        assert!(outcome.is_err_and(|reason| reason.contains("luhn")));
    }

    #[test]
    fn an_undersized_corpus_lists_every_floor_it_misses() {
        let classes = crate::redaction::corpus::parse_classes(
            r#"[{"class": "only-hex", "tier": "high", "count": 3, "template": "k{hex:12}"}]"#,
        )
        .unwrap();
        let generated = Generated {
            items: crate::redaction::corpus::generate_items(&classes, 1).unwrap(),
            sentences: Vec::new(),
        };
        let corpus = Corpus {
            classes,
            amendments: crate::redaction::corpus::Amendments {
                substitute: true,
                source_rev: "x".to_string(),
                planted_count: 0,
                sentences: Vec::new(),
            },
            seed: 1,
        };
        let failures = floor_failures(&corpus, &generated);
        assert_eq!(failures.len(), 6);
    }
}
