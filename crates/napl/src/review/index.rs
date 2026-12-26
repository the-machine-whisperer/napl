use std::collections::BTreeSet;
use std::path::Path;

const HEADER: usize = 12;
const FIXED: usize = 62;
const EXTENDED: u16 = 0x4000;

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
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

pub fn parse_index(bytes: &[u8]) -> Option<BTreeSet<String>> {
    let version = number(bytes, 4)?;
    if !bytes.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let mut paths: BTreeSet<String> = BTreeSet::new();
    let mut previous: Vec<u8> = Vec::new();
    let mut at = HEADER;
    for _ in 0..number(bytes, 8)? {
        let start = at;
        let flags = u16::from_be_bytes(bytes.get(at + FIXED - 2..at + FIXED)?.try_into().ok()?);
        at += FIXED + if flags & EXTENDED != 0 { 2 } else { 0 };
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
        paths.insert(String::from_utf8(path.clone()).ok()?);
        previous = path;
    }
    Some(paths)
}

pub fn tracked_paths(workspace: &Path) -> Option<BTreeSet<String>> {
    match std::fs::read(crate::git::git_dir(workspace)?.join("index")) {
        Ok(bytes) => parse_index(&bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(BTreeSet::new()),
        Err(_) => None,
    }
}
