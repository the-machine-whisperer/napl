use crate::hit::{Hit, Tier};
use crate::seen::Seen;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Open,
    Word,
    Url,
}

pub type Accept = fn(&str, usize, usize) -> bool;

#[derive(Clone, Copy)]
pub enum Needs {
    Anything,
    AnyOf(&'static [&'static str]),
    Check(fn(&Seen) -> bool),
}

#[derive(Clone, Copy)]
pub struct Spec {
    pub rule: &'static str,
    pub tier: Tier,
    pub pattern: &'static str,
    pub groups: &'static [usize],
    pub left: Edge,
    pub right: Edge,
    pub needs: Needs,
    pub accept: Accept,
}

pub struct Pattern {
    spec: Spec,
    regex: OnceLock<Regex>,
}

impl Pattern {
    pub fn rule(&self) -> &'static str {
        self.spec.rule
    }

    pub fn regex(&self) -> &Regex {
        self.regex.get_or_init(|| {
            Regex::new(self.spec.pattern)
                .unwrap_or_else(|error| panic!("rule {} does not compile: {error}", self.spec.rule))
        })
    }
}

pub fn always(_text: &str, _start: usize, _end: usize) -> bool {
    true
}

pub const fn spec(
    rule: &'static str,
    tier: Tier,
    pattern: &'static str,
    left: Edge,
    right: Edge,
) -> Spec {
    Spec {
        rule,
        tier,
        pattern,
        groups: &[],
        left,
        right,
        needs: Needs::Anything,
        accept: always,
    }
}

pub const fn needing(needs: Needs, spec: Spec) -> Spec {
    Spec { needs, ..spec }
}

pub fn compile(specs: &[Spec]) -> Vec<Pattern> {
    specs
        .iter()
        .map(|spec| Pattern {
            spec: *spec,
            regex: OnceLock::new(),
        })
        .collect()
}

fn may_match(needs: Needs, seen: &Seen) -> bool {
    match needs {
        Needs::Anything => true,
        Needs::AnyOf(literals) => literals.iter().any(|literal| seen.text().contains(literal)),
        Needs::Check(check) => check(seen),
    }
}

fn edge_ok(edge: Edge, neighbour: Option<char>) -> bool {
    let Some(ch) = neighbour else {
        return true;
    };
    match edge {
        Edge::Open => true,
        Edge::Word => !(ch.is_ascii_alphanumeric() || ch == '_'),
        Edge::Url => !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
    }
}

pub fn find(pattern: &Pattern, text: &str) -> Vec<Hit> {
    find_in(pattern, &Seen::new(text))
}

pub fn find_in(pattern: &Pattern, seen: &Seen) -> Vec<Hit> {
    let spec = &pattern.spec;
    let text = seen.text();
    if !may_match(spec.needs, seen) {
        return Vec::new();
    }
    pattern
        .regex()
        .captures_iter(text)
        .filter_map(|captures| {
            let span = spec
                .groups
                .iter()
                .find_map(|group| captures.get(*group))
                .or_else(|| captures.get(0))?;
            let (start, end) = (span.start(), span.end());
            let fits = edge_ok(spec.left, text[..start].chars().next_back())
                && edge_ok(spec.right, text[end..].chars().next())
                && (spec.accept)(text, start, end);
            fits.then_some(Hit {
                start,
                end,
                tier: spec.tier,
                rule: spec.rule,
            })
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn never(_text: &str, _start: usize, _end: usize) -> bool {
        false
    }

    #[test]
    fn a_word_edge_rejects_a_match_inside_a_longer_word() {
        let patterns = compile(&[spec("t", Tier::High, "ab[0-9]{2}", Edge::Word, Edge::Word)]);
        assert_eq!(find(&patterns[0], "see ab12 now").len(), 1);
        assert!(find(&patterns[0], "xab12").is_empty());
        assert!(find(&patterns[0], "ab123").is_empty());
        assert_eq!(find(&patterns[0], "(ab12)").len(), 1);
    }

    #[test]
    fn a_url_edge_also_rejects_a_hyphen_neighbour() {
        let patterns = compile(&[spec("t", Tier::High, "ab[0-9]{2}", Edge::Url, Edge::Url)]);
        assert!(find(&patterns[0], "-ab12").is_empty());
        assert!(find(&patterns[0], "ab12-").is_empty());
        assert_eq!(find(&patterns[0], "ab12.").len(), 1);
    }

    #[test]
    fn a_capture_group_narrows_the_span_and_the_first_participating_group_wins() {
        let narrowed = Spec {
            groups: &[1, 2],
            ..spec(
                "t",
                Tier::Medium,
                r#"key=(?:"([a-z]+)"|([0-9]+))"#,
                Edge::Open,
                Edge::Open,
            )
        };
        let patterns = compile(&[narrowed]);
        let quoted = find(&patterns[0], r#"key="abc""#);
        assert_eq!((quoted[0].start, quoted[0].end), (5, 8));
        let bare = find(&patterns[0], "key=1234");
        assert_eq!((bare[0].start, bare[0].end), (4, 8));
    }

    #[test]
    fn an_accept_function_can_refuse_a_match() {
        let refused = Spec {
            accept: never,
            ..spec("t", Tier::High, "ab", Edge::Open, Edge::Open)
        };
        assert!(find(&compile(&[refused])[0], "ab").is_empty());
    }

    #[test]
    fn offsets_are_utf8_byte_offsets() {
        let patterns = compile(&[spec("t", Tier::High, "ab[0-9]{2}", Edge::Word, Edge::Word)]);
        let hits = find(&patterns[0], "\u{e9}\u{e9} ab12");
        assert_eq!((hits[0].start, hits[0].end), (5, 9));
    }
}
