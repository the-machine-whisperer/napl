//! Atom and sentence segmentation of one prompt source.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Frontmatter,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomKind {
    Fence,
    Field,
    Heading,
    Prose,
    Code,
    Blank,
}

/// One atom: its exact bytes, where it sits, what it is, and its frontmatter key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Atom {
    pub text: String,
    pub region: Region,
    pub kind: AtomKind,
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Previous {
    None,
    Blank,
    Heading,
    FenceOpen,
    FenceContent,
    FenceClose,
    List,
    Plain,
}

fn split_lines(source: &str) -> Vec<&str> {
    source.split_inclusive('\n').collect()
}

fn content_of(line: &str) -> &str {
    line.strip_suffix('\n').unwrap_or(line)
}

fn is_blank(content: &str) -> bool {
    content.bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_fence(content: &str) -> bool {
    content.trim_start_matches([' ', '\t']).starts_with("```")
}

fn is_heading(content: &str) -> bool {
    content.starts_with('#')
}

fn is_list_item(content: &str) -> bool {
    let rest = content.trim_start_matches([' ', '\t']);
    let bytes = rest.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1] == b' ' {
        return true;
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    digits > 0
        && bytes.len() >= digits + 2
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1] == b' '
}

/// The frontmatter key a line opens, if it opens one.
pub fn field_key(content: &str) -> Option<String> {
    let bytes = content.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphanumeric() || first == b'_') {
        return None;
    }
    let len = bytes
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-')
        .count();
    (bytes.get(len) == Some(&b':')).then(|| content[..len].to_string())
}

fn frontmatter_close(lines: &[&str]) -> Option<usize> {
    if lines.first().map(|line| content_of(line)) != Some("---") {
        return None;
    }
    (1..lines.len()).find(|index| content_of(lines[*index]) == "---")
}

fn push_or_extend(atoms: &mut Vec<Atom>, starts: bool, fresh: Atom) {
    match atoms.last_mut() {
        Some(last) if !starts => last.text.push_str(&fresh.text),
        _ => atoms.push(fresh),
    }
}

fn body_kind(content: &str) -> AtomKind {
    if is_fence(content) {
        AtomKind::Code
    } else if is_heading(content) {
        AtomKind::Heading
    } else if is_blank(content) {
        AtomKind::Blank
    } else {
        AtomKind::Prose
    }
}

fn next_previous(previous: Previous, content: &str) -> Previous {
    let in_fence = matches!(previous, Previous::FenceOpen | Previous::FenceContent);
    if in_fence {
        if is_fence(content) {
            Previous::FenceClose
        } else {
            Previous::FenceContent
        }
    } else if is_fence(content) {
        Previous::FenceOpen
    } else if is_blank(content) {
        Previous::Blank
    } else if is_heading(content) {
        Previous::Heading
    } else if is_list_item(content) {
        Previous::List
    } else {
        Previous::Plain
    }
}

fn starts_body_atom(previous: Previous, content: &str) -> bool {
    match previous {
        Previous::None => true,
        Previous::FenceOpen | Previous::FenceContent => false,
        _ => {
            is_fence(content)
                || is_heading(content)
                || is_list_item(content)
                || (!is_blank(content)
                    && matches!(
                        previous,
                        Previous::Blank | Previous::Heading | Previous::FenceClose
                    ))
        }
    }
}

/// Segment a prompt source into atoms: frontmatter atoms first, then body atoms.
/// A source without a closed frontmatter block is all body.
pub fn atoms_of(source: &str) -> Vec<Atom> {
    let lines = split_lines(source);
    let mut atoms: Vec<Atom> = Vec::new();
    let body_start = match frontmatter_close(&lines) {
        Some(close) => {
            for (index, line) in lines.iter().enumerate().take(close + 1) {
                let key = if index > 0 && index < close {
                    field_key(content_of(line))
                } else {
                    None
                };
                let starts = index == 0 || index == close || key.is_some();
                let kind = if key.is_some() {
                    AtomKind::Field
                } else {
                    AtomKind::Fence
                };
                let fresh = Atom {
                    text: (*line).to_string(),
                    region: Region::Frontmatter,
                    kind,
                    key,
                };
                push_or_extend(&mut atoms, starts, fresh);
            }
            close + 1
        }
        None => 0,
    };
    let mut previous = Previous::None;
    for line in lines.iter().skip(body_start) {
        let content = content_of(line);
        let starts = starts_body_atom(previous, content);
        let fresh = Atom {
            text: (*line).to_string(),
            region: Region::Body,
            kind: body_kind(content),
            key: None,
        };
        push_or_extend(&mut atoms, starts, fresh);
        previous = next_previous(previous, content);
    }
    atoms
}

/// Split an atom's text into sentences: a cut after `.`, `!` or `?` followed by
/// whitespace and an uppercase letter or a digit. The pieces concatenate back to
/// the text.
pub fn sentences_of(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut spans: Vec<String> = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if matches!(bytes[index], b'.' | b'!' | b'?') {
            let mut look = index + 1;
            while look < bytes.len() && matches!(bytes[look], b' ' | b'\t' | b'\n' | b'\r') {
                look += 1;
            }
            let opens = bytes
                .get(look)
                .is_some_and(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
            if look > index + 1 && opens {
                spans.push(text[start..look].to_string());
                start = look;
                index = look;
                continue;
            }
        }
        index += 1;
    }
    spans.push(text[start..].to_string());
    spans
}
