use crate::config::RedactConfig;
use crate::library::{marker_for, redact, RuleHit};
use crate::scan::matches_of;

pub const PREVIEW_WINDOW: usize = 8 * 1024;

const MARGIN: usize = 1024;
const FOLD_GROWTH: usize = 4;
const LATER_GAPS: usize = 8;
const KEY_START: &str = "-----BEGIN ";
const LINE_BREAKS: [char; 2] = ['\n', '\r'];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub text: String,
    pub whole: bool,
}

#[derive(Clone, Copy)]
struct OpenKey {
    start: usize,
    header: bool,
}

fn char_floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len()))
        .rev()
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0)
}

fn margin(config: &RedactConfig) -> usize {
    let longest = config
        .deny
        .iter()
        .chain(&config.home)
        .chain(&config.user)
        .map(String::len)
        .max()
        .unwrap_or(0);
    MARGIN.max(longest * FOLD_GROWTH)
}

fn line_start(text: &str) -> usize {
    text.rfind(LINE_BREAKS).map_or(0, |at| at + 1)
}

fn open_key(window: &str) -> Option<OpenKey> {
    if !window.contains(KEY_START) {
        return None;
    }
    let blocks = matches_of("private-key-block", window);
    let headers = matches_of("private-key-header", window);
    let unclosed = headers
        .iter()
        .find(|header| {
            !blocks
                .iter()
                .any(|block| block.start <= header.start && header.start < block.end)
        })
        .map(|header| OpenKey {
            start: header.start,
            header: true,
        });
    let unfinished = window
        .match_indices(KEY_START)
        .find(|(at, found)| {
            !headers.iter().any(|header| header.start == *at)
                && window[at + found.len()..].bytes().all(|byte| {
                    byte.is_ascii_uppercase() || byte.is_ascii_digit() || b" -".contains(&byte)
                })
        })
        .map(|(start, _)| OpenKey {
            start,
            header: false,
        });
    unclosed
        .into_iter()
        .chain(unfinished)
        .min_by_key(|key| key.start)
}

fn key_cut(window: &str, key: OpenKey) -> usize {
    let line = line_start(&window[..key.start]);
    let parted = window[line..key.start]
        .chars()
        .next_back()
        .is_none_or(char::is_whitespace);
    if parted {
        key.start
    } else {
        line
    }
}

fn hidden(hits: &[RuleHit], at: usize) -> bool {
    let after = hits.partition_point(|hit| hit.start <= at);
    after > 0 && at < hits[after - 1].end
}

fn last_break(window: &str, hits: &[RuleHit]) -> Option<usize> {
    window
        .match_indices(LINE_BREAKS)
        .map(|(at, _)| at)
        .rfind(|at| !hidden(hits, *at))
}

fn later_gap(window: &str, hits: &[RuleHit]) -> Option<usize> {
    let mut within = false;
    let starts: Vec<usize> = window
        .char_indices()
        .filter_map(|(at, ch)| {
            let gap = ch.is_whitespace() && !hidden(hits, at);
            let opens = gap && !within;
            within = gap;
            opens.then_some(at)
        })
        .collect();
    starts.iter().rev().nth(LATER_GAPS - 1).copied()
}

fn open_quote(window: &str) -> Option<usize> {
    let bytes = window.as_bytes();
    (line_start(window)..bytes.len())
        .filter(|at| matches!(bytes[*at], b':' | b'='))
        .find_map(|at| {
            let quote = at
                + 1
                + bytes[at + 1..]
                    .iter()
                    .take_while(|byte| matches!(byte, b' ' | b'\t'))
                    .count();
            let mark = *bytes.get(quote)?;
            (matches!(mark, b'"' | b'\'') && !bytes[quote + 1..].contains(&mark)).then_some(quote)
        })
}

fn shown_until(window: &str, hits: &[RuleHit], cut: usize) -> String {
    let mut out = String::with_capacity(cut);
    let mut copied = 0;
    for hit in hits.iter().take_while(|hit| hit.end <= cut) {
        out.push_str(&window[copied..hit.start]);
        out.push_str(&marker_for(&hit.class));
        copied = hit.end;
    }
    out.push_str(&window[copied..cut]);
    out
}

pub fn redact_head(text: &str, config: &RedactConfig) -> Head {
    if text.len() <= PREVIEW_WINDOW {
        return Head {
            text: redact(text, config).text,
            whole: true,
        };
    }
    let window = &text[..char_floor(text, PREVIEW_WINDOW)];
    let hits = redact(window, config).hits;
    let key = open_key(window);
    let separated = last_break(window, &hits).max(later_gap(window, &hits));
    let mut cut =
        char_floor(window, window.len().saturating_sub(margin(config))).min(separated.unwrap_or(0));
    if let Some(key) = key {
        cut = cut.min(key_cut(window, key));
    }
    if last_break(window, &hits).is_none_or(|at| at < cut) {
        cut = cut.min(open_quote(window).map_or(cut, |quote| quote + 1));
    }
    if let Some(hit) = hits.iter().find(|hit| hit.start < cut && cut < hit.end) {
        cut = hit.start;
    }
    let mut shown = shown_until(window, &hits, cut);
    if key.is_some_and(|key| key.header && key.start == cut) {
        shown.push_str(&marker_for("private-key"));
    }
    Head {
        text: shown,
        whole: false,
    }
}
