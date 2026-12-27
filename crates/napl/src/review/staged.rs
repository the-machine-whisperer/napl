use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::index::{parse_entries, Entry};
use super::inflate::zlib;
use crate::git::{common_git_dir, enclosing_repository, git_dir};

const BLOB: u8 = 3;
const OFFSET_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;
const MAX_DEPTH: usize = 256;
const MAX_ALTERNATES: usize = 5;
const FANOUT: u64 = 8;
const IDX_MAGIC: [u8; 8] = [0xff, b't', b'O', b'c', 0, 0, 0, 2];

#[derive(Debug)]
pub struct Staged {
    entries: Option<BTreeMap<String, Entry>>,
    prefix: String,
    objects: Vec<PathBuf>,
    width: usize,
}

fn invalid(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

pub fn repository_prefix(workspace: &Path) -> String {
    let real = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    enclosing_repository(&real)
        .and_then(|repository| {
            let below = real.strip_prefix(&repository).ok()?.to_str()?.to_string();
            (!below.is_empty()).then(|| format!("{below}/"))
        })
        .unwrap_or_default()
}

fn id_length(common: &Path) -> usize {
    let config = std::fs::read_to_string(common.join("config")).unwrap_or_default();
    let wide = config.lines().any(|line| {
        line.split_once('=').is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("objectformat") && value.trim() == "sha256"
        })
    });
    if wide {
        32
    } else {
        20
    }
}

fn alternates(objects: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if found.iter().any(|known| known == objects) {
        return;
    }
    found.push(objects.to_path_buf());
    if depth >= MAX_ALTERNATES {
        return;
    }
    let listed =
        std::fs::read_to_string(objects.join("info").join("alternates")).unwrap_or_default();
    for line in listed.lines().map(str::trim) {
        if !line.is_empty() && !line.starts_with('#') {
            alternates(&objects.join(line), depth + 1, found);
        }
    }
}

pub fn open(workspace: &Path, index: Option<&Path>) -> io::Result<Option<Staged>> {
    let (Some(own), Some(common)) = (git_dir(workspace), common_git_dir(workspace)) else {
        return Ok(None);
    };
    let index = index.map_or_else(|| own.join("index"), Path::to_path_buf);
    let width = id_length(&common);
    let entries = match std::fs::read(&index) {
        Ok(bytes) => parse_entries(&bytes, width),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(BTreeMap::new()),
        Err(err) => return Err(err),
    };
    let mut objects = Vec::new();
    alternates(&common.join("objects"), 0, &mut objects);
    Ok(Some(Staged {
        entries,
        prefix: repository_prefix(workspace),
        objects,
        width,
    }))
}

fn hex(id: &[u8]) -> String {
    let mut out = String::with_capacity(id.len() * 2);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn exact<const N: usize>(file: &mut File, at: u64) -> io::Result<[u8; N]> {
    let mut held = [0u8; N];
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(&mut held)?;
    Ok(held)
}

fn word(file: &mut File, at: u64) -> io::Result<u32> {
    Ok(u32::from_be_bytes(exact::<4>(file, at)?))
}

fn packed_offset(index: &Path, id: &[u8]) -> io::Result<Option<u64>> {
    let mut file = File::open(index)?;
    if exact::<8>(&mut file, 0)? != IDX_MAGIC {
        return Ok(None);
    }
    let first = usize::from(id[0]);
    let mut low = if first == 0 {
        0
    } else {
        word(&mut file, FANOUT + 4 * (first as u64 - 1))?
    };
    let mut high = word(&mut file, FANOUT + 4 * first as u64)?;
    let total = u64::from(word(&mut file, FANOUT + 4 * 255)?);
    let width = id.len() as u64;
    let names = FANOUT + 1024;
    let mut held = vec![0u8; id.len()];
    while low < high {
        let middle = low + (high - low) / 2;
        file.seek(SeekFrom::Start(names + u64::from(middle) * width))?;
        file.read_exact(&mut held)?;
        match held.as_slice().cmp(id) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => {
                let offsets = names + total * width + total * 4;
                let found = word(&mut file, offsets + u64::from(middle) * 4)?;
                if found & 0x8000_0000 == 0 {
                    return Ok(Some(u64::from(found)));
                }
                let wide = offsets + total * 4 + u64::from(found & 0x7fff_ffff) * 8;
                return Ok(Some(u64::from_be_bytes(exact::<8>(&mut file, wide)?)));
            }
        }
    }
    Ok(None)
}

fn byte(source: &mut impl Read) -> io::Result<u8> {
    let mut one = [0u8; 1];
    source.read_exact(&mut one)?;
    Ok(one[0])
}

fn size_of(delta: &[u8], at: &mut usize) -> io::Result<usize> {
    let mut size = 0usize;
    let mut shift = 0;
    loop {
        let next = *delta.get(*at).ok_or_else(|| invalid("a short delta"))?;
        *at += 1;
        size |= usize::from(next & 0x7f) << shift;
        shift += 7;
        if next & 0x80 == 0 {
            return Ok(size);
        }
        if shift > 49 {
            return Err(invalid("a delta size too long"));
        }
    }
}

fn applied(base: &[u8], delta: &[u8]) -> io::Result<Vec<u8>> {
    let mut at = 0;
    let (expected, wanted) = (size_of(delta, &mut at)?, size_of(delta, &mut at)?);
    if expected != base.len() {
        return Err(invalid("a delta against another base"));
    }
    let mut out = Vec::new();
    while let Some(&op) = delta.get(at) {
        at += 1;
        if op & 0x80 != 0 {
            let (mut offset, mut length) = (0usize, 0usize);
            for bit in 0..7 {
                if op & (1 << bit) == 0 {
                    continue;
                }
                let value = usize::from(*delta.get(at).ok_or_else(|| invalid("a short delta"))?);
                at += 1;
                if bit < 4 {
                    offset |= value << (8 * bit);
                } else {
                    length |= value << (8 * (bit - 4));
                }
            }
            let length = if length == 0 { 0x10000 } else { length };
            out.extend_from_slice(
                base.get(offset..offset + length)
                    .ok_or_else(|| invalid("a delta copy past its base"))?,
            );
        } else if op != 0 {
            let end = at + usize::from(op);
            out.extend_from_slice(delta.get(at..end).ok_or_else(|| invalid("a short delta"))?);
            at = end;
        } else {
            return Err(invalid("a reserved delta op"));
        }
    }
    if out.len() != wanted {
        return Err(invalid("a delta of the wrong size"));
    }
    Ok(out)
}

impl Staged {
    pub fn readable(&self) -> bool {
        self.entries.is_some()
    }

    fn entry(&self, path: &str) -> Option<&Entry> {
        self.entries
            .as_ref()?
            .get(&format!("{}{path}", self.prefix))
    }

    pub fn tracked(&self) -> Option<BTreeSet<String>> {
        Some(
            self.entries
                .as_ref()?
                .keys()
                .filter_map(|path| path.strip_prefix(self.prefix.as_str()).map(str::to_string))
                .collect(),
        )
    }

    pub fn read(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(entry) = self.entry(path).filter(|entry| entry.is_file()) else {
            return Ok(None);
        };
        let (kind, payload) = self
            .object(&entry.id, 0)
            .map_err(|err| io::Error::new(err.kind(), format!("the staged {path}: {err}")))?;
        if kind != BLOB {
            return Err(invalid(format!("the staged {path} is not a blob")));
        }
        Ok(Some(payload))
    }

    pub(super) fn object(&self, id: &[u8], depth: usize) -> io::Result<(u8, Vec<u8>)> {
        if depth > MAX_DEPTH {
            return Err(invalid("a delta chain too deep"));
        }
        let name = hex(id);
        for objects in &self.objects {
            let loose = objects.join(&name[..2]).join(&name[2..]);
            match File::open(&loose) {
                Ok(file) => return unwrapped(&zlib(&mut BufReader::new(file))?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        for objects in &self.objects {
            let Ok(packs) = std::fs::read_dir(objects.join("pack")) else {
                continue;
            };
            for pack in packs.flatten() {
                let index = pack.path();
                if index.extension().is_none_or(|extension| extension != "idx") {
                    continue;
                }
                if let Some(offset) = packed_offset(&index, id)? {
                    return self.packed(&index.with_extension("pack"), offset, depth);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("git object {name} is not in this repository"),
        ))
    }

    fn packed(&self, pack: &Path, offset: u64, depth: usize) -> io::Result<(u8, Vec<u8>)> {
        if depth > MAX_DEPTH {
            return Err(invalid("a delta chain too deep"));
        }
        let mut source = BufReader::new(File::open(pack)?);
        source.seek(SeekFrom::Start(offset))?;
        let mut next = byte(&mut source)?;
        let kind = (next >> 4) & 7;
        while next & 0x80 != 0 {
            next = byte(&mut source)?;
        }
        match kind {
            OFFSET_DELTA => {
                let mut next = byte(&mut source)?;
                let mut back = u64::from(next & 0x7f);
                while next & 0x80 != 0 {
                    next = byte(&mut source)?;
                    back = ((back + 1) << 7) | u64::from(next & 0x7f);
                }
                let delta = zlib(&mut source)?;
                let base = offset
                    .checked_sub(back)
                    .ok_or_else(|| invalid("a delta base before the pack"))?;
                let (kind, base) = self.packed(pack, base, depth + 1)?;
                Ok((kind, applied(&base, &delta)?))
            }
            REF_DELTA => {
                let mut id = vec![0u8; self.width];
                source.read_exact(&mut id)?;
                let delta = zlib(&mut source)?;
                let (kind, base) = self.object(&id, depth + 1)?;
                Ok((kind, applied(&base, &delta)?))
            }
            _ => Ok((kind, zlib(&mut source)?)),
        }
    }
}

fn unwrapped(raw: &[u8]) -> io::Result<(u8, Vec<u8>)> {
    let split = raw
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid("a loose object with no header"))?;
    let kind = match raw[..split].split(|byte| *byte == b' ').next() {
        Some(b"blob") => BLOB,
        _ => 0,
    };
    Ok((kind, raw[split + 1..].to_vec()))
}
