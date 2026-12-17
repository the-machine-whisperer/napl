use std::sync::Arc;

use sha2::{Digest, Sha256};

const HASH_SHIFT: u32 = 14;
const INDENT_SHIFT: u32 = 8;
const INDENT_FIELD: u32 = 0x3f;
const LEN_FIELD: u32 = 0xff;
const DEEP_CODE: u32 = INDENT_FIELD;
const DEEP_FROM: i32 = DEEP_CODE as i32 - 1;
const GIT_INDENT_CAP: i32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    Script,
    Python,
    Rust,
    Go,
    Text,
}

impl Syntax {
    pub fn of_path(path: &str) -> Syntax {
        let extension = path.rsplit_once('.').map(|(_, extension)| extension);
        match extension {
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") => Syntax::Script,
            Some("py") => Syntax::Python,
            Some("rs") => Syntax::Rust,
            Some("go") => Syntax::Go,
            _ => Syntax::Text,
        }
    }

    pub fn tag(self) -> u8 {
        match self {
            Syntax::Script => 1,
            Syntax::Python => 2,
            Syntax::Rust => 3,
            Syntax::Go => 4,
            Syntax::Text => 5,
        }
    }

    pub fn from_tag(tag: u8) -> Option<Syntax> {
        match tag {
            1 => Some(Syntax::Script),
            2 => Some(Syntax::Python),
            3 => Some(Syntax::Rust),
            4 => Some(Syntax::Go),
            5 => Some(Syntax::Text),
            _ => None,
        }
    }

    fn drops(self, c: char) -> bool {
        if is_loose_space(c) {
            return true;
        }
        match self {
            Syntax::Script | Syntax::Python => c == ',' || c == ';',
            Syntax::Rust | Syntax::Go => c == ',',
            Syntax::Text => false,
        }
    }
}

fn is_loose_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

#[derive(Clone, Debug)]
pub struct LineMap {
    pub syntax: Syntax,
    pub prints: Vec<u32>,
    source: Option<Arc<[u8]>>,
}

impl PartialEq for LineMap {
    fn eq(&self, other: &LineMap) -> bool {
        self.syntax == other.syntax && self.prints == other.prints
    }
}

impl Eq for LineMap {}

impl LineMap {
    pub fn from_prints(syntax: Syntax, prints: Vec<u32>) -> LineMap {
        LineMap {
            syntax,
            prints,
            source: None,
        }
    }

    pub fn source(&self) -> Option<&[u8]> {
        self.source.as_deref()
    }

    pub fn from_bytes(bytes: &[u8], syntax: Syntax) -> LineMap {
        let mut prints = Vec::new();
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                prints.push(fingerprint(&bytes[start..index], true, syntax));
                start = index + 1;
            }
        }
        if start < bytes.len() {
            prints.push(fingerprint(&bytes[start..], false, syntax));
        }
        LineMap {
            syntax,
            prints,
            source: Some(Arc::from(bytes)),
        }
    }

    pub fn len(&self) -> usize {
        self.prints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.prints.is_empty()
    }
}

pub fn fingerprint(line: &[u8], terminated: bool, syntax: Syntax) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(line);
    if terminated {
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let hash = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) >> HASH_SHIFT;
    let (indent, low) = match leading_indent(line) {
        None => (0, loose_len(line, syntax)),
        Some(columns) if columns >= DEEP_FROM => (DEEP_CODE, (columns - DEEP_FROM) as u32),
        Some(columns) => (1 + columns as u32, loose_len(line, syntax)),
    };
    (hash << HASH_SHIFT) | (indent << INDENT_SHIFT) | low
}

fn leading_indent(line: &[u8]) -> Option<i32> {
    let mut columns: i32 = 0;
    for byte in line {
        match byte {
            b' ' => columns += 1,
            b'\t' => columns += 8 - columns % 8,
            b'\n' | b'\r' | 0x0b | 0x0c => {}
            _ => return Some(columns),
        }
        if columns >= GIT_INDENT_CAP {
            return Some(GIT_INDENT_CAP);
        }
    }
    None
}

fn loose_len(line: &[u8], syntax: Syntax) -> u32 {
    let text = String::from_utf8_lossy(line);
    let kept: usize = text
        .chars()
        .filter(|c| !syntax.drops(*c))
        .map(char::len_utf16)
        .sum();
    (kept as u32).min(LEN_FIELD)
}

pub fn indent_of(print: u32) -> i32 {
    match (print >> INDENT_SHIFT) & INDENT_FIELD {
        0 => -1,
        DEEP_CODE => DEEP_FROM + (print & LEN_FIELD) as i32,
        code => code as i32 - 1,
    }
}

pub fn is_deep(print: u32) -> bool {
    (print >> INDENT_SHIFT) & INDENT_FIELD == DEEP_CODE
}

pub fn loose_len_of(print: u32) -> u32 {
    if is_deep(print) {
        0
    } else {
        print & LEN_FIELD
    }
}

pub fn weight_of(print: u32) -> u64 {
    1 + u64::from(loose_len_of(print)) + indent_of(print).max(0) as u64
}
