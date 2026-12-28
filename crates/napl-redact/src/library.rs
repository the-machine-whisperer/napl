use crate::config::RedactConfig;
use crate::hit::{Hit, Tier};
use crate::scan::scan as scan_rules;
use regex::{Regex, RegexBuilder};
use std::cmp::Reverse;
use std::sync::OnceLock;

const MIN_SCRUB_USER: usize = 2;
const DENY_RANK: u8 = 1;
const MARKER_START: &str = "[redacted:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleHit {
    pub rule: String,
    pub class: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redaction {
    pub text: String,
    pub hits: Vec<RuleHit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
    rank: u8,
    rule: &'static str,
    class: &'static str,
}

fn class_of(rule: &str, tier: Tier) -> &'static str {
    match rule {
        "private-key-block" | "private-key-header" => "private-key",
        "high-entropy-string" => "high-entropy",
        "email" => "email",
        "phone-international" | "phone-us" => "phone",
        "payment-card" => "card",
        "iban" => "iban",
        "home-path" => "home-path",
        "username-field" => "username",
        _ if tier == Tier::High => "secret",
        _ => "credential",
    }
}

fn rank_of(tier: Tier) -> u8 {
    match tier {
        Tier::High => 0,
        Tier::Medium => 2,
        Tier::Pii => 3,
    }
}

fn rule_span(hit: &Hit) -> Span {
    Span {
        start: hit.start,
        end: hit.end,
        rank: rank_of(hit.tier),
        rule: hit.rule,
        class: class_of(hit.rule, hit.tier),
    }
}

fn marker() -> &'static Regex {
    static MARKER: OnceLock<Regex> = OnceLock::new();
    MARKER.get_or_init(|| {
        Regex::new(r"\[redacted:(?:secret|private-key|credential|high-entropy|email|phone|card|iban|home-path|username|deny)\]")
            .expect("the marker pattern compiles")
    })
}

fn markers(text: &str) -> Vec<(usize, usize)> {
    if !text.contains(MARKER_START) {
        return Vec::new();
    }
    marker()
        .find_iter(text)
        .map(|found| (found.start(), found.end()))
        .collect()
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn whole_token(text: &str, start: usize, end: usize) -> bool {
    let token = &text[start..end];
    let joins_left = token.chars().next().is_some_and(is_word)
        && text[..start].chars().next_back().is_some_and(is_word);
    let joins_right = token.chars().next_back().is_some_and(is_word)
        && text[end..].chars().next().is_some_and(is_word);
    !joins_left && !joins_right
}

struct Token<'a> {
    needle: &'a str,
    folded: Option<Regex>,
    rank: u8,
    rule: &'static str,
    class: &'static str,
}

fn token<'a>(needle: &'a str, rank: u8, rule: &'static str, class: &'static str) -> Token<'a> {
    Token {
        needle,
        folded: RegexBuilder::new(&regex::escape(needle))
            .case_insensitive(true)
            .build()
            .ok(),
        rank,
        rule,
        class,
    }
}

fn tokens(config: &RedactConfig) -> Vec<Token<'_>> {
    let denied = config
        .deny
        .iter()
        .filter(|entry| !entry.trim().is_empty())
        .map(|entry| token(entry, DENY_RANK, "deny-list", "deny"));
    let user = config
        .user
        .as_deref()
        .filter(|user| user.trim().len() >= MIN_SCRUB_USER)
        .map(|user| token(user, rank_of(Tier::Pii), "local-user", "username"));
    denied.chain(user).collect()
}

fn occurrences(text: &str, token: &Token) -> Vec<(usize, usize)> {
    match &token.folded {
        Some(pattern) => pattern
            .find_iter(text)
            .map(|found| (found.start(), found.end()))
            .collect(),
        None => text
            .match_indices(token.needle)
            .map(|(start, found)| (start, start + found.len()))
            .collect(),
    }
}

fn token_spans(text: &str, token: &Token) -> Vec<Span> {
    occurrences(text, token)
        .into_iter()
        .filter(|(start, end)| whole_token(text, *start, *end))
        .map(|(start, end)| Span {
            start,
            end,
            rank: token.rank,
            rule: token.rule,
            class: token.class,
        })
        .collect()
}

fn home_spans(text: &str, home: &str) -> Vec<Span> {
    let home = home.trim_end_matches(['/', '\\']);
    if home.len() < 2 {
        return Vec::new();
    }
    let continues = |ch: char| is_word(ch) || ch == '-' || ch == '.';
    text.match_indices(home)
        .map(|(start, found)| (start, start + found.len()))
        .filter(|(_, end)| {
            let mut rest = text[*end..].chars();
            match rest.next() {
                Some('.') => !rest.next().is_some_and(is_word),
                next => !next.is_some_and(continues),
            }
        })
        .map(|(start, end)| Span {
            start,
            end,
            rank: rank_of(Tier::Pii),
            rule: "home-directory",
            class: "home-path",
        })
        .collect()
}

fn detect(text: &str, tokens: &[Token], home: Option<&str>) -> Vec<Span> {
    let mut spans: Vec<Span> = scan_rules(text).iter().map(rule_span).collect();
    for token in tokens {
        spans.extend(token_spans(text, token));
    }
    if let Some(home) = home {
        spans.extend(home_spans(text, home));
    }
    spans
}

pub(crate) fn marker_for(class: &str) -> String {
    format!("[redacted:{class}]")
}

fn render(text: &str, spans: &[Span]) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(text.len());
    let mut placed = Vec::with_capacity(spans.len());
    let mut copied = 0;
    for span in spans {
        out.push_str(&text[copied..span.start]);
        let start = out.len();
        out.push_str(&marker_for(span.class));
        placed.push((start, out.len()));
        copied = span.end;
    }
    out.push_str(&text[copied..]);
    (out, placed)
}

fn enclosing(ranges: &[(usize, usize)], start: usize, end: usize) -> bool {
    let after = ranges.partition_point(|(from, _)| *from <= start);
    after > 0 && end <= ranges[after - 1].1
}

fn in_input(span: Span, placed: &[(usize, usize)], spans: &[Span]) -> Span {
    let map = |position: usize, is_end: bool| {
        let before = placed.partition_point(|(from, _)| {
            if is_end {
                *from < position
            } else {
                *from <= position
            }
        });
        let Some(index) = before.checked_sub(1) else {
            return position;
        };
        let (_, to) = placed[index];
        let inside = if is_end {
            position <= to
        } else {
            position < to
        };
        match (inside, is_end) {
            (true, true) => spans[index].end,
            (true, false) => spans[index].start,
            (false, _) => spans[index].end + (position - to),
        }
    };
    Span {
        start: map(span.start, false),
        end: map(span.end, true),
        ..span
    }
}

fn outside(span: Span, text: &str, fixed: &[(usize, usize)]) -> Vec<Span> {
    let first = fixed.partition_point(|(_, to)| *to <= span.start);
    let covering: Vec<(usize, usize)> = fixed[first..]
        .iter()
        .take_while(|(from, _)| *from < span.end)
        .copied()
        .collect();
    if covering.is_empty() {
        return vec![span];
    }
    let mut pieces = Vec::new();
    let mut start = span.start;
    for (from, to) in covering.into_iter().chain([(span.end, span.end)]) {
        if start < from && text[start..from].chars().any(char::is_alphanumeric) {
            pieces.push(Span {
                start,
                end: from,
                ..span
            });
        }
        start = start.max(to);
    }
    pieces
}

fn strength(span: &Span) -> (u8, bool, Reverse<usize>, &'static str) {
    (
        span.rank,
        span.rule == "high-entropy-string",
        Reverse(span.end - span.start),
        span.rule,
    )
}

fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start < last.end => {
                let winner = if strength(&span) < strength(last) {
                    span
                } else {
                    *last
                };
                *last = Span {
                    start: last.start,
                    end: last.end.max(span.end),
                    ..winner
                };
            }
            _ => merged.push(span),
        }
    }
    merged
}

fn same_cover(left: &[Span], right: &[Span]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| (a.start, a.end, a.class) == (b.start, b.end, b.class))
}

fn settled(text: &str, config: &RedactConfig) -> (String, Vec<Span>) {
    let fixed = markers(text);
    let tokens = tokens(config);
    let mut spans: Vec<Span> = Vec::new();
    loop {
        let (out, placed) = render(text, &spans);
        let shown = markers(&out);
        let found: Vec<Span> = detect(&out, &tokens, config.home.as_deref())
            .into_iter()
            .filter(|span| !enclosing(&shown, span.start, span.end))
            .flat_map(|span| outside(in_input(span, &placed, &spans), text, &fixed))
            .collect();
        let next = merge(spans.iter().copied().chain(found).collect());
        if same_cover(&spans, &next) {
            return (out, spans);
        }
        spans = next;
    }
}

fn reported(span: &Span) -> RuleHit {
    RuleHit {
        rule: span.rule.to_string(),
        class: span.class.to_string(),
        start: span.start,
        end: span.end,
    }
}

pub fn redact(text: &str, config: &RedactConfig) -> Redaction {
    let (out, spans) = settled(text, config);
    Redaction {
        text: out,
        hits: spans.iter().map(reported).collect(),
    }
}

pub fn scan(text: &str, config: &RedactConfig) -> Vec<RuleHit> {
    redact(text, config).hits
}

pub fn deny_matches(text: &str, config: &RedactConfig) -> Vec<RuleHit> {
    tokens(config)
        .iter()
        .filter(|token| token.class == "deny")
        .flat_map(|token| token_spans(text, token))
        .map(|span| RuleHit {
            rule: span.rule.to_string(),
            class: span.class.to_string(),
            start: span.start,
            end: span.end,
        })
        .collect()
}
