use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::fingerprint::{LineMap, Syntax};

pub const KIND: &str = "line-map";
pub const FORMAT_VERSION: u32 = 1;
const PAYLOAD_HEAD: usize = 1 + 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectError {
    Header,
    Kind,
    Version,
    Length,
    Syntax,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub file_hash: [u8; 32],
    pub map: LineMap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub name: String,
    pub bytes: u64,
    pub lines: usize,
    pub created: bool,
}

pub fn file_hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn payload(map: &LineMap, hash: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PAYLOAD_HEAD + 4 * map.len());
    out.push(map.syntax.tag());
    out.extend_from_slice(hash);
    for print in &map.prints {
        out.extend_from_slice(&print.to_le_bytes());
    }
    out
}

pub fn envelope(payload: &[u8]) -> Vec<u8> {
    let header = format!("napl-store {KIND} v{FORMAT_VERSION} {}\n", payload.len());
    let mut out = Vec::with_capacity(header.len() + payload.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn name_of(envelope: &[u8]) -> String {
    Sha256::digest(envelope)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn decode(envelope: &[u8]) -> Result<Decoded, ObjectError> {
    let newline = envelope
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(ObjectError::Header)?;
    let header = std::str::from_utf8(&envelope[..newline]).map_err(|_| ObjectError::Header)?;
    let mut fields = header.split(' ');
    if fields.next() != Some("napl-store") {
        return Err(ObjectError::Header);
    }
    if fields.next() != Some(KIND) {
        return Err(ObjectError::Kind);
    }
    if fields.next() != Some(&format!("v{FORMAT_VERSION}")[..]) {
        return Err(ObjectError::Version);
    }
    let declared: usize = fields
        .next()
        .and_then(|field| field.parse().ok())
        .ok_or(ObjectError::Header)?;
    let body = &envelope[newline + 1..];
    if body.len() != declared || body.len() < PAYLOAD_HEAD || (body.len() - PAYLOAD_HEAD) & 3 != 0 {
        return Err(ObjectError::Length);
    }
    let syntax = Syntax::from_tag(body[0]).ok_or(ObjectError::Syntax)?;
    let mut file_hash = [0u8; 32];
    file_hash.copy_from_slice(&body[1..PAYLOAD_HEAD]);
    let prints = body[PAYLOAD_HEAD..]
        .chunks(4)
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    Ok(Decoded {
        file_hash,
        map: LineMap::from_prints(syntax, prints),
    })
}

fn object_path(root: &Path, name: &str) -> PathBuf {
    root.join("objects").join(&name[..2]).join(&name[2..])
}

pub fn put(root: &Path, file_bytes: &[u8], syntax: Syntax) -> io::Result<Stored> {
    let map = LineMap::from_bytes(file_bytes, syntax);
    let framed = envelope(&payload(&map, &file_hash(file_bytes)));
    let name = name_of(&framed);
    let target = object_path(root, &name);
    let created = !target.exists();
    if created {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let staged = target.with_extension("tmp");
        fs::write(&staged, &framed)?;
        fs::rename(&staged, &target)?;
    }
    Ok(Stored {
        name,
        bytes: framed.len() as u64,
        lines: map.len(),
        created,
    })
}

pub fn get(root: &Path, name: &str) -> io::Result<Option<Decoded>> {
    if name.len() < 3 || !name.is_ascii() {
        return Ok(None);
    }
    match fs::read(object_path(root, name)) {
        Ok(bytes) => decode(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{error:?}"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
