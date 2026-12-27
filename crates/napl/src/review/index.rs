use std::collections::{BTreeMap, BTreeSet};

const HEADER: usize = 12;
const STAT: usize = 40;
const MODE: usize = 24;
const EXTENDED: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;
const STAGE: u16 = 0x3000;
const SPLIT_INDEX: &[u8] = b"link";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub mode: u32,
    pub id: Vec<u8>,
}

impl Entry {
    pub fn is_file(&self) -> bool {
        self.mode & 0o170_000 == 0o100_000
    }
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn flags_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn until_nul(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let rest = bytes.get(at..)?;
    rest.iter()
        .position(|byte| *byte == 0)
        .map(|end| &rest[..end])
}

fn strip_length(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let mut byte = *bytes.get(*at)?;
    *at += 1;
    let mut value = usize::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        byte = *bytes.get(*at)?;
        *at += 1;
        value = ((value + 1) << 7) | usize::from(byte & 0x7f);
    }
    Some(value)
}

fn split(bytes: &[u8], mut at: usize, id_len: usize) -> bool {
    while at + 8 + id_len <= bytes.len() {
        if &bytes[at..at + 4] == SPLIT_INDEX {
            return true;
        }
        match number(bytes, at + 4) {
            Some(size) => at += 8 + size as usize,
            None => break,
        }
    }
    false
}

pub fn parse_entries(bytes: &[u8], id_len: usize) -> Option<BTreeMap<String, Entry>> {
    let version = number(bytes, 4)?;
    if !bytes.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let fixed = STAT + id_len + 2;
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut previous: Vec<u8> = Vec::new();
    let mut at = HEADER;
    for _ in 0..number(bytes, 8)? {
        let start = at;
        let flags = flags_at(bytes, at + fixed - 2)?;
        let entry = Entry {
            mode: number(bytes, at + MODE)?,
            id: bytes.get(at + STAT..at + STAT + id_len)?.to_vec(),
        };
        at += fixed;
        let mut extended = 0;
        if flags & EXTENDED != 0 {
            extended = flags_at(bytes, at)?;
            at += 2;
        }
        let path = if version == 4 {
            let stripped = strip_length(bytes, &mut at)?;
            let suffix = until_nul(bytes, at)?;
            at += suffix.len() + 1;
            let mut path = previous
                .get(..previous.len().checked_sub(stripped)?)?
                .to_vec();
            path.extend_from_slice(suffix);
            path
        } else {
            let path = until_nul(bytes, at)?.to_vec();
            at += path.len();
            at = start + ((at - start) / 8 + 1) * 8;
            path
        };
        let name = String::from_utf8_lossy(&path).into_owned();
        if extended & INTENT_TO_ADD == 0 && (flags & STAGE == 0 || !entries.contains_key(&name)) {
            entries.insert(name, entry);
        }
        previous = path;
    }
    (!split(bytes, at, id_len)).then_some(entries)
}

pub fn parse_index(bytes: &[u8]) -> Option<BTreeSet<String>> {
    Some(parse_entries(bytes, 20)?.into_keys().collect())
}
