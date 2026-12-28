use crate::engine::{compile, find_in, Pattern};
use crate::heuristics;
use crate::hit::{settle, Hit};
use crate::personal::{self, iban_hits};
use crate::secrets;
use crate::seen::Seen;
use std::sync::OnceLock;

pub const RULES_VERSION: u32 = 1;

fn patterns() -> &'static [Pattern] {
    static SET: OnceLock<Vec<Pattern>> = OnceLock::new();
    SET.get_or_init(|| {
        let specs: Vec<_> = secrets::SPECS
            .iter()
            .chain(heuristics::SPECS)
            .chain(personal::SPECS)
            .copied()
            .collect();
        compile(&specs)
    })
}

pub(crate) fn matches_of(rule: &str, text: &str) -> Vec<Hit> {
    let seen = Seen::new(text);
    patterns()
        .iter()
        .filter(|pattern| pattern.rule() == rule)
        .flat_map(|pattern| find_in(pattern, &seen))
        .collect()
}

pub fn scan(text: &str) -> Vec<Hit> {
    let seen = Seen::new(text);
    let mut hits: Vec<Hit> = patterns()
        .iter()
        .flat_map(|pattern| find_in(pattern, &seen))
        .collect();
    hits.extend(iban_hits(text));
    settle(hits)
}

pub fn rule_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = secrets::SPECS
        .iter()
        .chain(heuristics::SPECS)
        .chain(personal::SPECS)
        .map(|spec| spec.rule)
        .collect();
    names.push("iban");
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_names_are_unique_across_the_three_tiers() {
        let mut names = rule_names();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    #[test]
    fn plain_prose_and_empty_text_report_nothing() {
        assert!(scan("").is_empty());
        assert!(scan("The module finishes when the store is read.").is_empty());
    }

    #[test]
    fn scanning_twice_gives_the_same_hits() {
        let text = "mail alice.example@site.org then call (415) 555-0132";
        assert_eq!(scan(text), scan(text));
        assert_eq!(scan(text).len(), 2);
    }
}
