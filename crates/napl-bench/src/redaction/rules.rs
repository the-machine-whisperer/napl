use super::corpus::{Class, Tier};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub tier: Tier,
    pub rule: String,
    pub start: usize,
    pub end: usize,
}

pub struct Reference<'corpus> {
    classes: Vec<&'corpus Class>,
}

impl<'corpus> Reference<'corpus> {
    pub fn from_classes(classes: &'corpus [Class]) -> Reference<'corpus> {
        Reference {
            classes: classes
                .iter()
                .filter(|class| class.tier != Tier::Clean)
                .collect(),
        }
    }

    pub fn scan(&self, text: &str) -> Vec<Hit> {
        let mut hits: Vec<Hit> = self
            .classes
            .iter()
            .flat_map(|class| {
                class
                    .template
                    .find_all(text)
                    .into_iter()
                    .map(|(start, end)| Hit {
                        tier: class.tier,
                        rule: class.name.clone(),
                        start,
                        end,
                    })
            })
            .collect();
        hits.sort_by(|left, right| {
            (left.start, left.end, &left.rule).cmp(&(right.start, right.end, &right.rule))
        });
        hits
    }

    pub fn high_matches(&self, text: &str) -> usize {
        self.scan(text)
            .iter()
            .filter(|hit| hit.tier == Tier::High)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redaction::corpus::{fixture_dir, generate, load};

    #[test]
    fn a_hit_carries_the_class_tier_and_span() {
        let classes = crate::redaction::corpus::parse_classes(
            r#"[
                {"class": "alpha-key", "tier": "high", "count": 1, "template": "ak_{hex:8}"},
                {"class": "mail", "tier": "pii", "count": 1, "template": "{lower:3-6}@{lower:3-6}.com"},
                {"class": "plain", "tier": "clean", "count": 1, "template": "ak_{digits:3}"}
            ]"#,
        )
        .unwrap();
        let reference = Reference::from_classes(&classes);
        let hits = reference.scan("see ak_0123abcd and bob@site.com");
        assert_eq!(hits.len(), 2);
        assert_eq!(
            (
                hits[0].tier,
                hits[0].rule.as_str(),
                hits[0].start,
                hits[0].end
            ),
            (Tier::High, "alpha-key", 4, 15)
        );
        assert_eq!((hits[1].tier, hits[1].rule.as_str()), (Tier::Pii, "mail"));
        assert_eq!(reference.high_matches("ak_0123abcd ak_ffffffff"), 2);
        assert!(reference.scan("ak_123 nothing here").is_empty());
    }

    #[test]
    fn the_reference_finds_every_sensitive_item_and_no_clean_one_in_the_committed_corpus() {
        let corpus = load(&fixture_dir(), None).unwrap();
        let generated = generate(&corpus).unwrap();
        let reference = Reference::from_classes(&corpus.classes);
        for item in &generated.items {
            let hits = reference.scan(&item.text);
            match item.tier {
                Tier::Clean => assert!(
                    hits.is_empty(),
                    "clean item {} of {} was flagged",
                    item.id,
                    item.class
                ),
                Tier::High => assert!(
                    hits.iter().any(|hit| hit.tier == Tier::High),
                    "{} #{}",
                    item.class,
                    item.id
                ),
                _ => assert!(!hits.is_empty(), "{} #{}", item.class, item.id),
            }
        }
    }
}
