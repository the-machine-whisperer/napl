#![cfg(feature = "proto")]

use crate::hit::Hit;
use crate::scan::{scan, RULES_VERSION};

pub type Server = fn(&str) -> Option<Vec<Hit>>;

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub items: usize,
    pub differing: Vec<usize>,
}

pub fn check(texts: &[String], server: Server) -> Report {
    let differing = texts
        .iter()
        .enumerate()
        .filter(|(_, text)| server(text).is_none_or(|hits| hits != scan(text)))
        .map(|(index, _)| index)
        .collect();
    Report {
        items: texts.len(),
        differing,
    }
}

pub fn summary(report: &Report) -> String {
    format!(
        "parity items={} differing={} rules_version={RULES_VERSION}",
        report.items,
        report.differing.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::server_hits;

    fn texts() -> Vec<String> {
        vec![
            "plain prose".to_string(),
            "mail bob.smith@site.org and call (415) 555-0132".to_string(),
            "tab\tand \"quotes\" and \\ and \u{e9}".to_string(),
        ]
    }

    fn silent_server(_text: &str) -> Option<Vec<Hit>> {
        Some(Vec::new())
    }

    fn failing_server(_text: &str) -> Option<Vec<Hit>> {
        None
    }

    #[test]
    fn the_real_server_agrees_with_the_client_on_every_text() {
        let report = check(&texts(), server_hits);
        assert_eq!(
            report,
            Report {
                items: 3,
                differing: Vec::new()
            }
        );
        assert_eq!(
            summary(&report),
            "parity items=3 differing=0 rules_version=1"
        );
    }

    #[test]
    fn a_server_that_misses_a_hit_is_counted_as_differing() {
        let report = check(&texts(), silent_server);
        assert_eq!(report.differing, vec![1]);
    }

    #[test]
    fn a_server_that_fails_is_counted_as_differing_for_every_text() {
        let report = check(&texts(), failing_server);
        assert_eq!(report.differing, vec![0, 1, 2]);
    }
}
