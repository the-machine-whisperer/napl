//! Attribution: the reference record relating prompt body line ranges and
//! generated line ranges, the one owned fact whose write path is the commit.
//!
//! An attribution update rides a commit for its module. Commit validates every
//! claim it makes against content it can recompute: the file paths against the
//! module's owned globs and the ingested candidate, the code line ranges against
//! the candidate bytes, the prompt line ranges against the current normalized
//! body. A claim that cannot be proven is rejected, never guessed past. The
//! record is content addressed and materialized as a view the language server
//! reads; freshness is a separate fact the module state carries.
//!
//! An entry is a reference and a reference has a direction: prompt-to-code, a
//! prompt body range naming generated lines, or code-to-prompt, a generated line
//! range naming a prompt body range. Validation is identical for both and
//! referential only, so nothing about a direction says the sentence describes the
//! code. A reference also carries a provenance block the compiler records at
//! staging time from what the caller supplied; every absent field reads
//! `unavailable`, never zero, never invented, and provenance never enters an
//! identity.

use std::collections::BTreeMap;

use napl_store::store_hash::{object_name, ObjectKind};
use serde_json::{json, Value};

use crate::error::{error, OutcomeCode, Result};
use crate::paths::is_under;
use crate::target::{is_owned_path, TargetDef};

/// What an absent provenance field reads as, everywhere it is served.
pub const UNAVAILABLE: &str = "unavailable";

/// The endpoint names a stale reference reports, in canonical order.
pub const ENDPOINTS: [&str; 2] = ["code", "prompt"];

/// Which way a reference was recorded. A record written before directions
/// existed carries no direction token and reads as `PromptToCode`: the migration
/// is a reading of the stored bytes, never a rewrite of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    PromptToCode,
    CodeToPrompt,
}

impl Direction {
    /// The record and query spelling of a direction.
    pub fn as_str(&self) -> &'static str {
        match self {
            Direction::PromptToCode => "prompt_to_code",
            Direction::CodeToPrompt => "code_to_prompt",
        }
    }

    /// Read a direction token. Anything the vocabulary does not name reads as
    /// the pre-direction default rather than failing the record.
    pub fn from_token(text: &str) -> Direction {
        match text {
            "code_to_prompt" => Direction::CodeToPrompt,
            _ => Direction::PromptToCode,
        }
    }
}

/// A usage-proxy session window: the evidence a capture verb records instead of
/// an aggregate.
///
/// It names the log rather than copying it, so nothing is summed at record time
/// and `napl cost` prices the span lazily at read time. The span is the line
/// numbers observed at staging, one-based and inclusive, over the log's bytes as
/// they stood then; the log is append-only, so a later reader sees at least
/// those lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindow {
    pub media_type: String,
    /// The log's path, workspace-relative, so no absolute path enters a record.
    pub log_path: String,
    pub session: String,
    pub line_start: u32,
    pub line_end: u32,
}

/// What a reference's recorded usage points at.
///
/// The envelope form is the receipt-era evidence reference a caller may supply
/// by hand. The window form is what the capture verbs record: the session window
/// itself, never a total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageRef {
    Envelope(String),
    Window(UsageWindow),
}

impl UsageRef {
    /// The one-line rendering a text reader (hover) is served.
    pub fn rendered(&self) -> String {
        match self {
            UsageRef::Envelope(reference) => reference.clone(),
            UsageRef::Window(window) => format!(
                "session {} lines {}-{} of {} ({})",
                window.session,
                window.line_start,
                window.line_end,
                window.log_path,
                window.media_type
            ),
        }
    }

    /// The structured value a JSON reader is served.
    pub fn as_json(&self) -> Value {
        match self {
            UsageRef::Envelope(reference) => Value::String(reference.clone()),
            UsageRef::Window(window) => json!({
                "lineEnd": window.line_end,
                "lineStart": window.line_start,
                "logPath": window.log_path,
                "mediaType": window.media_type,
                "session": window.session,
            }),
        }
    }
}

/// The provenance a reference carries: who recorded it, when, with which tool,
/// and against which usage evidence. Every field is optional because the caller
/// may supply none of them, and an absent field is served as `unavailable`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    pub model: Option<String>,
    pub timestamp: Option<String>,
    pub tool_version: Option<String>,
    pub usage: Option<UsageRef>,
}

impl Provenance {
    /// True when the caller supplied nothing at all, so the record carries no
    /// provenance block and every field reads `unavailable`.
    pub fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.timestamp.is_none()
            && self.tool_version.is_none()
            && self.usage.is_none()
    }

    /// The four fields in canonical order, each already resolved to the text a
    /// reader is served.
    pub fn served(&self) -> Vec<(&'static str, String)> {
        vec![
            ("model", or_unavailable(&self.model)),
            ("timestamp", or_unavailable(&self.timestamp)),
            ("toolVersion", or_unavailable(&self.tool_version)),
            (
                "usage",
                match &self.usage {
                    Some(usage) => usage.rendered(),
                    None => UNAVAILABLE.to_string(),
                },
            ),
        ]
    }

    /// The same four fields as a JSON object, where a recorded window keeps its
    /// structure rather than collapsing to a sentence.
    pub fn served_json(&self) -> Value {
        json!({
            "model": or_unavailable(&self.model),
            "timestamp": or_unavailable(&self.timestamp),
            "toolVersion": or_unavailable(&self.tool_version),
            "usage": match &self.usage {
                Some(usage) => usage.as_json(),
                None => Value::String(UNAVAILABLE.to_string()),
            },
        })
    }
}

fn or_unavailable(field: &Option<String>) -> String {
    match field {
        Some(value) => value.clone(),
        None => UNAVAILABLE.to_string(),
    }
}

/// One reference: a prompt body line range, the generated file and its line
/// range, a direction, a provenance block, and a human note. A law entry owns no
/// file at all: it is contract-level prose that governs the module rather than
/// any single path, so its `file` is `None` and its code line range is unused.
///
/// Either endpoint may instead be spelled whole. `whole_prompt` claims the entire
/// normalized body and `whole_file` claims the entire file, and in both cases the
/// numeric bounds are derived at validation time from the content itself rather
/// than transcribed. A whole claim is stored whole, so it survives any growth of
/// the thing it claims: retranscribing a line count is exactly the manual step
/// the spelling exists to remove.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub prompt_start: u32,
    pub prompt_end: u32,
    pub file: Option<String>,
    pub line_start: u32,
    pub line_end: u32,
    pub note: String,
    pub direction: Direction,
    pub provenance: Provenance,
    /// The prompt endpoint claims the whole normalized body.
    pub whole_prompt: bool,
    /// The code endpoint claims the whole file. Meaningless on a law entry, which
    /// has no file at all.
    pub whole_file: bool,
    /// The content hash of the code endpoint's bytes as the recorder wrote them:
    /// the file exactly as a capture verb left it. Present only on a reference a
    /// verb recorded, because only that recorder owns the bytes it is a claim
    /// about.
    pub code_hash: Option<String>,
    /// The content hash of the prompt endpoint's normalized body as the recorder
    /// validated it against.
    pub prompt_hash: Option<String>,
}

impl Entry {
    /// True when this reference carries the evidence a capture verb records:
    /// content hashes of both endpoints' post-edit bytes.
    pub fn self_affirming(&self) -> bool {
        self.code_hash.is_some() && self.prompt_hash.is_some()
    }

    /// Whether the working tree still holds exactly the bytes this reference
    /// names. A reference with no recorded hashes answers `false`: it carries no
    /// evidence, so it proves nothing either way.
    pub fn hashes_match(&self, code_bytes: Option<&[u8]>, prompt_body: &str) -> bool {
        let (Some(code_hash), Some(prompt_hash)) = (&self.code_hash, &self.prompt_hash) else {
            return false;
        };
        let Some(code_bytes) = code_bytes else {
            return false;
        };
        object_name(ObjectKind::Blob, code_bytes) == *code_hash
            && object_name(ObjectKind::Blob, prompt_body.as_bytes()) == *prompt_hash
    }
}

impl Entry {
    /// True when the entry owns no file: a law governing the whole module.
    pub fn is_law(&self) -> bool {
        self.file.is_none()
    }

    /// The reference object exactly as recorded, in the vocabulary the `--ref`
    /// contract uses.
    ///
    /// Verbatim is the point. A caller that just recorded a reference should be
    /// able to read back what went into the record without re-deriving it from
    /// the flag it passed, and a whole endpoint is served as the token `whole`
    /// rather than the numbers it happens to mean today.
    pub fn as_json(&self) -> Value {
        json!({
            "codeHash": self
                .code_hash
                .clone()
                .unwrap_or_else(|| UNAVAILABLE.to_string()),
            "direction": self.direction.as_str(),
            "file": self.file.clone().map_or(Value::Null, Value::String),
            "law": self.is_law(),
            "lines": if self.file.is_none() {
                Value::Null
            } else if self.whole_file {
                Value::String(WHOLE.to_string())
            } else {
                json!([self.line_start, self.line_end])
            },
            "note": self.note,
            "promptHash": self
                .prompt_hash
                .clone()
                .unwrap_or_else(|| UNAVAILABLE.to_string()),
            "promptLines": if self.whole_prompt {
                Value::String(WHOLE.to_string())
            } else {
                json!([self.prompt_start, self.prompt_end])
            },
            "provenance": self.provenance.served_json(),
        })
    }
}

/// The token a whole endpoint is spelled with, in the record and in a map an
/// author hands to `--attribution`.
pub const WHOLE: &str = "whole";

/// Fill in every whole endpoint's numeric bounds from the content it claims.
///
/// A whole claim is honest about being coarse and stores no numbers, so any
/// reader that serves line ranges resolves them here, once, against the bytes it
/// is serving. Content the resolver was not given leaves the endpoint at its
/// recorded bounds: the reader knows nothing about it, so it invents nothing.
pub fn resolve_whole(
    attribution: &mut Attribution,
    prompt_body_lines: u32,
    file_lines: &BTreeMap<String, u32>,
) {
    for entry in &mut attribution.entries {
        if entry.whole_prompt && prompt_body_lines >= 1 {
            entry.prompt_start = 1;
            entry.prompt_end = prompt_body_lines;
        }
        if entry.whole_file {
            if let Some(count) = entry.file.as_ref().and_then(|file| file_lines.get(file)) {
                if *count >= 1 {
                    entry.line_start = 1;
                    entry.line_end = *count;
                }
            }
        }
    }
}

const WHOLE_MAP_NOTE: &str =
    "the whole prompt body governs the whole file: the first map for this module, honestly coarse";

/// Whether a reference is one of the map [`whole_map`] writes: both ends whole
/// under its note, which nobody claimed.
pub fn is_automatic(entry: &Entry) -> bool {
    entry.whole_prompt && entry.whole_file && entry.note == WHOLE_MAP_NOTE
}

/// The trivial whole map a module's first add stages when no map is supplied and
/// none is recorded to transport.
///
/// Every staged file is claimed in full by the whole prompt body. It is honestly
/// coarse and says so in its note, and it is the reason the cold path to a
/// verified first commit is write the prompt, write the code, `add`, `commit`,
/// with attribution present and fresh rather than absent.
pub fn whole_map(module: &str, target: &str, files: &BTreeMap<String, Vec<u8>>) -> Attribution {
    let entries: Vec<Entry> = files
        .keys()
        .map(|file| Entry {
            prompt_start: 1,
            prompt_end: 1,
            file: Some(file.clone()),
            line_start: 1,
            line_end: 1,
            note: WHOLE_MAP_NOTE.to_string(),
            direction: Direction::PromptToCode,
            provenance: Provenance::default(),
            whole_prompt: true,
            whole_file: true,
            code_hash: None,
            prompt_hash: None,
        })
        .collect();
    Attribution {
        module: module.to_string(),
        target: target.to_string(),
        stale: false,
        entries,
    }
}

/// One claim as an answer lists it when it leaves a record.
pub(crate) fn dropped_claim(index: usize, entry: &Entry) -> Value {
    let recorded = entry.as_json();
    json!({
        "file": recorded["file"],
        "index": index as u64,
        "lines": recorded["lines"],
        "note": recorded["note"],
        "promptLines": recorded["promptLines"],
    })
}

/// How a reference reads right now: fresh, or stale with both endpoints named.
///
/// Staleness is a fact about the pair, so a drifted end stales the reference at
/// both of its endpoints: the sentence whose code moved and the code whose
/// sentence changed. This is computed at read time from the records and the
/// working tree and is never stored as a transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceStatus {
    pub stale: bool,
    pub endpoints: Vec<&'static str>,
}

impl ReferenceStatus {
    /// The status word a reader is served.
    pub fn as_str(&self) -> &'static str {
        if self.stale {
            "stale"
        } else {
            "fresh"
        }
    }
}

/// Derive a reference's status from the three ways an end changes: a record the
/// escape hatch never proved, a prompt side that differs from the bytes the
/// record was written against, and a code side that differs from the committed
/// bytes.
pub fn reference_status(
    record_stale: bool,
    prompt_drifted: bool,
    code_drifted: bool,
) -> ReferenceStatus {
    let stale = record_stale || prompt_drifted || code_drifted;
    ReferenceStatus {
        stale,
        endpoints: if stale {
            ENDPOINTS.to_vec()
        } else {
            Vec::new()
        },
    }
}

/// One reference's freshness verdict, the single analysis every consumer reads.
///
/// A reference a capture verb recorded carries the content hash of each
/// endpoint's post-edit bytes, and freshness reads those first: while the working
/// tree still holds exactly those bytes the reference is fresh, whatever the
/// committed baseline says, because recording a reference and advancing the
/// baseline are different acts. Everything else falls back to the three ways an
/// end changes. The document, the language server, and status all call this, so
/// the editor can never squiggle what the command line calls fresh.
pub fn entry_reference_status(
    entry: &Entry,
    record_stale: bool,
    prompt_drifted: bool,
    code_drifted: bool,
    code_bytes: Option<&[u8]>,
    pending_body: &str,
) -> ReferenceStatus {
    if entry.self_affirming() {
        let fresh = entry.hashes_match(code_bytes, pending_body);
        return ReferenceStatus {
            stale: !fresh,
            endpoints: if fresh {
                Vec::new()
            } else {
                ENDPOINTS.to_vec()
            },
        };
    }
    reference_status(record_stale, prompt_drifted, code_drifted)
}

/// True when working-tree bytes no longer hash to the committed blob a reference
/// points at. An unknown committed blob or an unreadable working file is not
/// drift: the reader knows nothing, so it claims nothing.
pub fn code_drifted(committed_blob: Option<&str>, working_bytes: Option<&[u8]>) -> bool {
    match (committed_blob, working_bytes) {
        (Some(blob), Some(bytes)) => object_name(ObjectKind::Blob, bytes) != blob,
        _ => false,
    }
}

/// A parsed attribution record for one module and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub module: String,
    pub target: String,
    /// True when the record was installed through the `--no-verify` escape hatch
    /// and therefore was never proven against the content it points at.
    pub stale: bool,
    pub entries: Vec<Entry>,
}

/// The whole `--attribution` map contract, carried by every refusal a supplied
/// map earns.
///
/// A map file that does not parse, or parses into the wrong shape, is answered
/// the way a bad `--ref` payload is answered: with all of it at once. Every
/// field with its meaning, the closed vocabularies, and one complete valid
/// example whose bytes can be written to a file and passed straight back. A bare
/// "not parseable" makes the author reverse engineer a grammar the tool already
/// knows, one attempt at a time.
pub fn map_contract() -> Value {
    json!({
        "directions": [
            Direction::CodeToPrompt.as_str(),
            Direction::PromptToCode.as_str(),
        ],
        "claims": "as soon as one entry has `claim`, or the file has a top-level `edits: true`, every entry of the file edits the recorded claims: `claim: <index>`, the index listedClaims gives, replaces that claim; `claim: <index>` with `drop: true` and no other member removes it; an entry without `claim` is added. Every listed claim is named exactly once, a recorded claim that is not listed may be named too, and every other recorded claim is carried. A file in which no entry has `claim` holds one entry per listed claim, in the order listed, or the complete map",
        "claimsExample": "module: \"example\"\ntarget: \"rust\"\nstale: false\nentries:\n  - claim: 0\n  - claim: 2\n    drop: true\n  - claim: 3\n    promptLines:\n      - 4\n      - 9\n    file: \"crates/example/src/greet.rs\"\n    lines:\n      - 12\n      - 18\n    note: \"replaces the claim at index 3\"\n  - promptLines: whole\n    file: \"crates/example/src/new.rs\"\n    lines: whole\n    note: \"has no claim member, so it is added\"\n",
        "example": "module: \"example\"\ntarget: \"rust\"\nstale: false\nentries:\n  - promptLines:\n      - 4\n      - 9\n    file: \"crates/example/src/greet.rs\"\n    lines:\n      - 12\n      - 18\n    note: \"the greeting the second paragraph asks for\"\n  - promptLines: whole\n    file: \"crates/example/src/all.rs\"\n    lines: whole\n    note: \"claimed whole, so no line count is ever transcribed\"\n  - promptLines:\n      - 1\n      - 3\n    law: true\n    note: \"a law: contract prose governing the module rather than any one path\"\n",
        "fields": [
            {
                "meaning": "the module the map belongs to, by its name in the prompt frontmatter",
                "name": "module",
                "required": true,
            },
            {
                "meaning": "the target name the map is recorded under",
                "name": "target",
                "required": true,
            },
            {
                "meaning": "whether the record was installed unproven through --no-verify; a hand-written map says false",
                "name": "stale",
                "required": true,
            },
            {
                "meaning": "the sequence of claims; each item is one reference entry",
                "name": "entries",
                "required": true,
            },
            {
                "meaning": "true to read the whole file as edits of the recorded claims even where no entry has claim, so entries are added and every recorded claim is carried; never recorded",
                "name": "edits",
                "required": false,
            },
            {
                "meaning": "entry: the index of the recorded claim this entry replaces, as listedClaims gives it; never recorded",
                "name": "entries[].claim",
                "required": false,
            },
            {
                "meaning": "entry: true beside claim, and nothing else, to remove that claim; never recorded",
                "name": "entries[].drop",
                "required": false,
            },
            {
                "meaning": "entry: the prompt endpoint, either a two-item sequence of 1-based inclusive body line numbers or the token \"whole\" for the entire body",
                "name": "entries[].promptLines",
                "required": true,
            },
            {
                "meaning": "entry: the workspace-relative generated file the code endpoint names, inside the module's owned globs; omit it and set law: true instead for an entry that owns no file",
                "name": "entries[].file",
                "required": false,
            },
            {
                "meaning": "entry: the code endpoint, either a two-item sequence of 1-based inclusive line numbers in that file or the token \"whole\" for the entire file; required whenever file is present",
                "name": "entries[].lines",
                "required": false,
            },
            {
                "meaning": "entry: true for a law, an entry that owns no file and governs the module as contract-level prose; mutually exclusive with file and lines",
                "name": "entries[].law",
                "required": false,
            },
            {
                "meaning": "entry: free text recorded with the reference; absent reads as the empty note",
                "name": "entries[].note",
                "required": false,
            },
            {
                "meaning": "entry: which way the reference was recorded, one of the direction values listed here; absent reads as prompt_to_code",
                "name": "entries[].direction",
                "required": false,
            },
            {
                "meaning": "entry: recorded model, timestamp, tool version, and usage reference; every absent field reads \"unavailable\" and none of it enters an identity",
                "name": "entries[].provenance",
                "required": false,
            },
            {
                "meaning": "entry: the content hash of the code endpoint's bytes as a capture verb wrote them; written only by a recorder that owned those bytes, and it is what lets a later add affirm this region without a hand-authored map",
                "name": "entries[].codeHash",
                "required": false,
            },
            {
                "meaning": "entry: the content hash of the normalized prompt body the reference was validated against, recorded beside codeHash by the same recorder",
                "name": "entries[].promptHash",
                "required": false,
            },
        ],
        "spellings": "block and flow spell the same map: `lines: [4, 9]` and its two-line block form are one value, and an entry may be written `- {promptLines: [4, 9], file: \"...\", lines: [12, 18]}` or as an indented block",
        "flag": "--attribution",
        "shape": "a YAML document: module, target, stale, and an entries sequence",
        "wholeToken": WHOLE,
    })
}

/// Why a map stopped being readable, located exactly.
///
/// A reader that answers "carries no entries" over a file whose third line has a
/// broken construct sends the author to bisect their own document. The line and
/// the construct are what turn the refusal into an edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapParseError {
    /// One-based line of the map file the reader stopped at, or 0 when the
    /// document as a whole is what is wrong.
    pub line: u32,
    /// The construct the reader was reading when it stopped.
    pub construct: String,
    pub detail: String,
}

impl MapParseError {
    fn at(line: u32, construct: &str, detail: String) -> MapParseError {
        MapParseError {
            line,
            construct: construct.to_string(),
            detail,
        }
    }
}

/// Parse an attribution record from its YAML view.
///
/// A record the parser cannot make sense of yields `None` rather than an error,
/// so a reader degrades to empty instead of blocking on a malformed byte. The
/// seat that has an author to answer, `--attribution`, reads through
/// `parse_detailed` instead and serves the exact line and construct.
pub fn parse(text: &str) -> Option<Attribution> {
    parse_detailed(text).ok()
}

/// Parse an attribution map, locating the exact construct that stopped the
/// reader.
///
/// The value grammar is the body directives' grammar, so block and flow
/// spellings of one map are one map: `lines: [4, 9]` and its two-line block form
/// parse identically, and an entry may be written as a flow mapping or as an
/// indented block. Two spellings of the same document can never disagree,
/// because they reduce to the same values here.
pub fn parse_detailed(text: &str) -> std::result::Result<Attribution, MapParseError> {
    every_entry(read_map(text)?)
}

fn every_entry(read: ReadMap) -> std::result::Result<Attribution, MapParseError> {
    let mut entries = Vec::new();
    for item in read.items {
        entries.push(item.entry.ok_or_else(|| unreadable_entry(item.line))?);
    }
    Ok(Attribution {
        module: read.module,
        target: read.target,
        stale: read.stale,
        entries,
    })
}

/// What one entry of a supplied map does to the recorded claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimEdit {
    Replace(usize, Entry),
    Drop(usize),
    Add(Entry),
}

/// A map handed to `--attribution`, read one of its two ways.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppliedMap {
    /// No entry names a claim: the entries are the map.
    Entries(Attribution),
    /// The file says `edits: true`, or at least one entry names a claim, so
    /// every entry is an edit of the recorded claims.
    Claims {
        module: String,
        target: String,
        edits: Vec<ClaimEdit>,
    },
}

/// Parse a supplied `--attribution` map. `edits`, `claim` and `drop` are read
/// here and nowhere else, so none is ever part of a record.
pub fn parse_supplied(text: &str) -> std::result::Result<SuppliedMap, MapParseError> {
    let read = read_map(text)?;
    if !read.edits && !read.items.iter().any(|item| item.claim.is_some()) {
        return every_entry(read).map(SuppliedMap::Entries);
    }
    let mut edits = Vec::new();
    for item in read.items {
        edits.push(claim_edit(item)?);
    }
    Ok(SuppliedMap::Claims {
        module: read.module,
        target: read.target,
        edits,
    })
}

fn claim_edit(item: MapItem) -> std::result::Result<ClaimEdit, MapParseError> {
    let refuse = |detail: &str| MapParseError::at(item.line, "claim entry", detail.to_string());
    let index = match &item.claim {
        Some(values) => Some(
            values
                .first()
                .filter(|_| values.len() == 1)
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or_else(|| refuse("`claim:` takes one index, as listedClaims gives it"))?,
        ),
        None => None,
    };
    let Some(drop) = item.drop else {
        let entry = item.entry.ok_or_else(|| unreadable_entry(item.line))?;
        return Ok(match index {
            Some(index) => ClaimEdit::Replace(index, entry),
            None => ClaimEdit::Add(entry),
        });
    };
    match index {
        Some(index) if drop == ["true"] && !item.other_members => Ok(ClaimEdit::Drop(index)),
        _ => Err(refuse(
            "`drop: true` removes the claim that `claim:` names, and takes no other member",
        )),
    }
}

/// One entry of a map as read, before anyone decides what `claim` and `drop`
/// mean in it.
struct MapItem {
    line: u32,
    claim: Option<Vec<String>>,
    drop: Option<Vec<String>>,
    other_members: bool,
    entry: Option<Entry>,
}

struct ReadMap {
    module: String,
    target: String,
    stale: bool,
    edits: bool,
    items: Vec<MapItem>,
}

fn unreadable_entry(line: u32) -> MapParseError {
    MapParseError::at(
        line,
        "entry",
        "the entry names neither a readable file with lines nor a law with a prompt range"
            .to_string(),
    )
}

fn read_map(text: &str) -> std::result::Result<ReadMap, MapParseError> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut module: Option<String> = None;
    let mut target: Option<String> = None;
    let mut stale = false;
    let mut edits = false;
    let mut entries: Vec<MapItem> = Vec::new();
    let mut in_entries = false;
    let mut entries_line = 0u32;
    let mut entry_indent: Option<usize> = None;
    let mut current: Vec<(String, Vec<String>)> = Vec::new();
    let mut current_line = 0u32;
    let mut pending_key: Option<String> = None;

    for (index, raw) in unified.split('\n').enumerate() {
        let line = index as u32 + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent == 0 {
            if in_entries {
                flush_entry(&mut current, current_line, &mut entries)?;
                in_entries = false;
            }
            let Some((key, value)) = raw.split_once(':') else {
                return Err(MapParseError::at(
                    line,
                    "top-level key",
                    format!("{raw:?} is not a `key: value` line"),
                ));
            };
            match key.trim() {
                "module" => module = Some(unquote(value.trim())),
                "target" => target = Some(unquote(value.trim())),
                "stale" => stale = value.trim() == "true",
                "edits" => edits = value.trim() == "true",
                "entries" => {
                    in_entries = true;
                    entries_line = line;
                    entry_indent = None;
                    let value = value.trim();
                    if !value.is_empty() {
                        for item in flow_items(value).ok_or_else(|| {
                            MapParseError::at(
                                line,
                                "flow sequence",
                                format!("{value:?} does not close as a flow sequence"),
                            )
                        })? {
                            let mut fields: Vec<(String, Vec<String>)> = Vec::new();
                            read_flow_mapping(&mut fields, &item, line)?;
                            flush_entry(&mut fields, line, &mut entries)?;
                        }
                        in_entries = false;
                    }
                }
                _ => {}
            }
            pending_key = None;
            continue;
        }
        if !in_entries {
            continue;
        }
        let trimmed = raw.trim_start();
        let is_item = trimmed == "-" || trimmed.starts_with("- ");
        let starts_entry = is_item && entry_indent.map(|width| indent <= width).unwrap_or(true);
        if starts_entry {
            flush_entry(&mut current, current_line, &mut entries)?;
            entry_indent = Some(indent);
            current_line = line;
            pending_key = None;
            let rest = trimmed.strip_prefix("- ").unwrap_or("").trim();
            if !rest.is_empty() {
                append_field(&mut current, &mut pending_key, rest, line)?;
            }
            continue;
        }
        if is_item {
            let value = trimmed.strip_prefix("- ").unwrap_or("").trim();
            let Some(key) = pending_key.clone() else {
                return Err(MapParseError::at(
                    line,
                    "sequence item",
                    format!("{value:?} is a sequence item under no key"),
                ));
            };
            if let Some(slot) = current.iter_mut().find(|(field, _)| field == &key) {
                slot.1.push(unquote(value));
            }
            continue;
        }
        append_field(&mut current, &mut pending_key, trimmed, line)?;
    }
    if in_entries {
        flush_entry(&mut current, current_line, &mut entries)?;
    }

    let module = module.ok_or_else(|| {
        MapParseError::at(0, "document", "the map names no `module:`".to_string())
    })?;
    if entries.is_empty() {
        return Err(MapParseError::at(
            entries_line,
            "entries sequence",
            "the `entries:` sequence yielded no readable entry".to_string(),
        ));
    }
    Ok(ReadMap {
        module,
        target: target.unwrap_or_default(),
        stale,
        edits,
        items: entries,
    })
}

/// Turn the fields read so far into an item, or say which entry refused.
fn flush_entry(
    current: &mut Vec<(String, Vec<String>)>,
    line: u32,
    items: &mut Vec<MapItem>,
) -> std::result::Result<(), MapParseError> {
    if current.is_empty() {
        return Ok(());
    }
    let member = |name: &str| {
        current
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, values)| values.clone())
    };
    let item = MapItem {
        line,
        claim: member("claim"),
        drop: member("drop"),
        other_members: current
            .iter()
            .any(|(key, _)| key != "claim" && key != "drop"),
        entry: build_entry(current),
    };
    if item.entry.is_none() && (item.claim.is_none() || item.drop.is_none()) {
        return Err(unreadable_entry(line));
    }
    items.push(item);
    current.clear();
    Ok(())
}

fn append_field(
    current: &mut Vec<(String, Vec<String>)>,
    pending_key: &mut Option<String>,
    text: &str,
    line: u32,
) -> std::result::Result<(), MapParseError> {
    if text.starts_with('{') {
        return read_flow_mapping(current, text, line);
    }
    let Some((key, value)) = text.split_once(':') else {
        return Err(MapParseError::at(
            line,
            "entry field",
            format!("{text:?} is not a `key: value` field"),
        ));
    };
    let key = key.trim().to_string();
    let value = value.trim();
    if value.is_empty() {
        current.push((key.clone(), Vec::new()));
        *pending_key = Some(key);
        return Ok(());
    }
    if value.starts_with('[') {
        let items = flow_items(value).ok_or_else(|| {
            MapParseError::at(
                line,
                "flow sequence",
                format!("{value:?} does not close as a flow sequence"),
            )
        })?;
        current.push((key, items.iter().map(|item| unquote(item)).collect()));
        *pending_key = None;
        return Ok(());
    }
    current.push((key, vec![unquote(value)]));
    *pending_key = None;
    Ok(())
}

/// Read one entry written as a flow mapping into the same field list a block
/// entry produces, so the two spellings reduce to identical values.
fn read_flow_mapping(
    current: &mut Vec<(String, Vec<String>)>,
    text: &str,
    line: u32,
) -> std::result::Result<(), MapParseError> {
    let inner = text
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .ok_or_else(|| {
            MapParseError::at(
                line,
                "flow mapping",
                format!("{text:?} does not close as a flow mapping"),
            )
        })?;
    for field in split_top_level(inner) {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        let Some((key, value)) = split_key(field) else {
            return Err(MapParseError::at(
                line,
                "flow mapping field",
                format!("{field:?} is not a `key: value` field"),
            ));
        };
        let value = value.trim();
        if value.starts_with('[') {
            let items = flow_items(value).ok_or_else(|| {
                MapParseError::at(
                    line,
                    "flow sequence",
                    format!("{value:?} does not close as a flow sequence"),
                )
            })?;
            current.push((
                key.trim().to_string(),
                items.iter().map(|item| unquote(item)).collect(),
            ));
            continue;
        }
        current.push((key.trim().to_string(), vec![unquote(value)]));
    }
    Ok(())
}

/// The key of a `key: value` field, split at the first colon outside a quoted
/// scalar or a nested flow construct.
fn split_key(field: &str) -> Option<(&str, &str)> {
    let bytes = field.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    for (index, byte) in bytes.iter().enumerate() {
        match quote {
            Some(open) => {
                if *byte == open {
                    quote = None;
                }
            }
            None => match byte {
                b'"' | b'\'' => quote = Some(*byte),
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                b':' if depth == 0 => return Some((&field[..index], &field[index + 1..])),
                _ => {}
            },
        }
    }
    None
}

/// The items of a flow sequence, or `None` when it does not close.
fn flow_items(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?.strip_suffix(']')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    Some(
        split_top_level(inner)
            .into_iter()
            .map(|item| item.trim().to_string())
            .collect(),
    )
}

/// Split on commas that sit outside quotes and outside nested flow constructs.
fn split_top_level(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut current = String::new();
    for c in text.chars() {
        match quote {
            Some(open) => {
                current.push(c);
                if c == open {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    current.push(c);
                }
                '[' | '{' => {
                    depth += 1;
                    current.push(c);
                }
                ']' | '}' => {
                    depth = depth.saturating_sub(1);
                    current.push(c);
                }
                ',' if depth == 0 => {
                    out.push(std::mem::take(&mut current));
                }
                _ => current.push(c),
            },
        }
    }
    out.push(current);
    out
}

fn build_entry(fields: &[(String, Vec<String>)]) -> Option<Entry> {
    let mut prompt: Option<(u32, u32)> = None;
    let mut lines: Option<(u32, u32)> = None;
    let mut whole_prompt = false;
    let mut whole_file = false;
    let mut saw_prompt_key = false;
    let mut saw_lines_key = false;
    let mut file: Option<String> = None;
    let mut note = String::new();
    let mut law = false;
    let mut code_hash: Option<String> = None;
    let mut prompt_hash: Option<String> = None;
    let mut direction = Direction::default();
    let mut provenance = Provenance::default();
    let mut window_media_type: Option<String> = None;
    let mut window_log_path: Option<String> = None;
    let mut window_session: Option<String> = None;
    let mut window_line_start: Option<u32> = None;
    let mut window_line_end: Option<u32> = None;
    for (key, values) in fields {
        match key.as_str() {
            "promptLines" => {
                saw_prompt_key = true;
                if is_whole(values) {
                    whole_prompt = true;
                } else {
                    prompt = pair(values);
                }
            }
            "lines" => {
                saw_lines_key = true;
                if is_whole(values) {
                    whole_file = true;
                } else {
                    lines = pair(values);
                }
            }
            "file" => file = values.first().cloned(),
            "law" => law = values.first().map(|v| v == "true").unwrap_or(false),
            "note" => note = values.first().cloned().unwrap_or_default(),
            "codeHash" => code_hash = values.first().cloned(),
            "promptHash" => prompt_hash = values.first().cloned(),
            "direction" => {
                direction = values
                    .first()
                    .map(|value| Direction::from_token(value))
                    .unwrap_or_default()
            }
            "model" => provenance.model = values.first().cloned(),
            "timestamp" => provenance.timestamp = values.first().cloned(),
            "toolVersion" => provenance.tool_version = values.first().cloned(),
            "usage" => provenance.usage = values.first().cloned().map(UsageRef::Envelope),
            "usageMediaType" => window_media_type = values.first().cloned(),
            "usageLogPath" => window_log_path = values.first().cloned(),
            "usageSession" => window_session = values.first().cloned(),
            "usageLineStart" => window_line_start = values.first().and_then(|v| v.parse().ok()),
            "usageLineEnd" => window_line_end = values.first().and_then(|v| v.parse().ok()),
            _ => {}
        }
    }
    if let (Some(media_type), Some(log_path), Some(session), Some(start), Some(end)) = (
        window_media_type,
        window_log_path,
        window_session,
        window_line_start,
        window_line_end,
    ) {
        provenance.usage = Some(UsageRef::Window(UsageWindow {
            media_type,
            log_path,
            session,
            line_start: start,
            line_end: end,
        }));
    }
    if !saw_prompt_key {
        whole_prompt = true;
    }
    if !saw_lines_key && !law {
        whole_file = true;
    }
    let (prompt_start, prompt_end) = match prompt {
        Some(pair) => pair,
        None if whole_prompt => (1, 1),
        None => return None,
    };
    if law {
        return Some(Entry {
            prompt_start,
            prompt_end,
            file: None,
            line_start: 0,
            line_end: 0,
            note,
            direction,
            provenance,
            whole_prompt,
            whole_file: false,
            code_hash,
            prompt_hash,
        });
    }
    let (line_start, line_end) = match lines {
        Some(pair) => pair,
        None if whole_file => (1, 1),
        None => return None,
    };
    Some(Entry {
        prompt_start,
        prompt_end,
        file: Some(file?),
        line_start,
        line_end,
        note,
        direction,
        provenance,
        whole_prompt,
        whole_file,
        code_hash,
        prompt_hash,
    })
}

/// True when an endpoint was spelled `whole` rather than as a pair of numbers.
fn is_whole(values: &[String]) -> bool {
    matches!(values.first(), Some(only) if only.trim() == WHOLE) && values.len() == 1
}

fn pair(values: &[String]) -> Option<(u32, u32)> {
    let first = values.first()?.parse::<u32>().ok()?;
    let second = values.get(1)?.parse::<u32>().ok()?;
    Some((first.min(second), first.max(second)))
}

fn unquote(text: &str) -> String {
    let quoted = text.len() >= 2
        && ((text.starts_with('"') && text.ends_with('"'))
            || (text.starts_with('\'') && text.ends_with('\'')));
    if !quoted {
        return text.to_string();
    }
    let inner = &text[1..text.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Render a scalar as a quoted, escaped YAML value.
///
/// A module name is any non-empty single-line scalar, so every name the record
/// carries is written quoted rather than interpolated raw: a name holding YAML
/// metacharacters reparses to the identical name. `unquote` is the exact
/// inverse.
fn quoted(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// A note reduced to the small character set the view grammar round trips: a
/// double quote or a newline in a note would break the flat YAML the parser
/// reads back, so both collapse deterministically.
fn sanitize_note(note: &str) -> String {
    note.replace(['\n', '\r'], " ").replace('"', "'")
}

/// Serialize an attribution to its canonical YAML view.
///
/// This is a pure function of the record: the same attribution serializes to the
/// same bytes, which is what lets the view double as the content-addressed
/// record. Entries are emitted in the order they arrive, so a producer controls
/// the record's shape and the compiler only proves it.
pub fn to_yaml(attribution: &Attribution) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&format!("module: {}\n", quoted(&attribution.module)));
    out.push_str(&format!("target: {}\n", quoted(&attribution.target)));
    out.push_str(&format!("stale: {}\n", attribution.stale));
    out.push_str("entries:\n");
    for entry in &attribution.entries {
        if entry.whole_prompt {
            out.push_str(&format!("  - promptLines: {WHOLE}\n"));
        } else {
            out.push_str("  - promptLines:\n");
            out.push_str(&format!("      - {}\n", entry.prompt_start));
            out.push_str(&format!("      - {}\n", entry.prompt_end));
        }
        match &entry.file {
            Some(file) => {
                out.push_str(&format!("    file: {}\n", quoted(file)));
                if entry.whole_file {
                    out.push_str(&format!("    lines: {WHOLE}\n"));
                } else {
                    out.push_str("    lines:\n");
                    out.push_str(&format!("      - {}\n", entry.line_start));
                    out.push_str(&format!("      - {}\n", entry.line_end));
                }
            }
            None => out.push_str("    law: true\n"),
        }
        out.push_str(&format!(
            "    note: {}\n",
            quoted(&sanitize_note(&entry.note))
        ));
        if let Some(code_hash) = &entry.code_hash {
            out.push_str(&format!("    codeHash: {}\n", quoted(code_hash)));
        }
        if let Some(prompt_hash) = &entry.prompt_hash {
            out.push_str(&format!("    promptHash: {}\n", quoted(prompt_hash)));
        }
        if entry.direction != Direction::PromptToCode {
            out.push_str(&format!("    direction: {}\n", entry.direction.as_str()));
        }
        if !entry.provenance.is_empty() {
            out.push_str("    provenance:\n");
            for (key, value) in provenance_fields(&entry.provenance) {
                out.push_str(&format!(
                    "      {key}: {}\n",
                    quoted(&sanitize_note(&value))
                ));
            }
        }
    }
    out.into_bytes()
}

/// The provenance fields a record actually carries, in canonical order. A field
/// the caller never supplied is absent from the bytes rather than written as an
/// invented value, which is what lets it read `unavailable` later.
fn provenance_fields(provenance: &Provenance) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    if let Some(model) = &provenance.model {
        out.push(("model", model.clone()));
    }
    if let Some(timestamp) = &provenance.timestamp {
        out.push(("timestamp", timestamp.clone()));
    }
    if let Some(tool_version) = &provenance.tool_version {
        out.push(("toolVersion", tool_version.clone()));
    }
    match &provenance.usage {
        Some(UsageRef::Envelope(reference)) => out.push(("usage", reference.clone())),
        Some(UsageRef::Window(window)) => {
            out.push(("usageLineEnd", window.line_end.to_string()));
            out.push(("usageLineStart", window.line_start.to_string()));
            out.push(("usageLogPath", window.log_path.clone()));
            out.push(("usageMediaType", window.media_type.clone()));
            out.push(("usageSession", window.session.clone()));
        }
        None => {}
    }
    out
}

/// The content identity of an attribution record: the blob name of its canonical
/// view. The view the language server reads is these same bytes.
pub fn record_hash(attribution: &Attribution) -> String {
    object_name(ObjectKind::Blob, &to_yaml(attribution))
}

/// The workspace-relative path an attribution view materializes at.
///
/// The module name is a record key here, so it goes through the reversible
/// segment encoding rather than into the path raw. A name already drawn from the
/// safe subset keeps its on-disk spelling.
pub fn view_path(module: &str) -> String {
    format!(
        ".napl/attribution/{}.yaml",
        crate::paths::encode_name(module)
    )
}

/// Re-root every entry's file prefix from `old_root` to `dest`, leaving line
/// content untouched. This is the only recomputation a relocation performs on an
/// attribution: the mapping's lines are the same lines, at a new placement.
pub fn remap_prefix(attribution: &mut Attribution, old_root: &str, dest: &str) {
    let prefix = format!("{old_root}/");
    for entry in &mut attribution.entries {
        if let Some(file) = &entry.file {
            if let Some(rest) = file.strip_prefix(&prefix) {
                entry.file = Some(format!("{dest}/{rest}"));
            }
        }
    }
}

/// The number of lines a body of text addresses.
fn line_count(text: &str) -> u32 {
    text.lines().count() as u32
}

/// Validate every claim an attribution update makes, before anything installs.
///
/// A claim the compiler cannot prove from content is `invalid-candidate`, named
/// exactly: a file outside the module's owned outputs or absent from the
/// candidate, a code line range past the end of its file, a prompt line range
/// past the end of the normalized body. An update that maps nothing is rejected
/// too, so an empty update can never stand in for a real one.
///
/// Validation is referential and nothing more, and it is the same for both
/// directions: a code-to-prompt reference proves the same claims a
/// prompt-to-code reference proves, checked the same way. Nothing semantic is
/// examined, so the record never implies the sentence describes the code.
pub fn validate(
    target: &TargetDef,
    root: &str,
    module: &str,
    candidate_files: &BTreeMap<String, Vec<u8>>,
    prompt_body_lines: u32,
    attribution: &Attribution,
) -> Result<()> {
    let bad = |why: String| error(OutcomeCode::InvalidCandidate, why);
    if attribution.module != module {
        return Err(bad(format!(
            "attribution names module {:?} but the commit is for {module:?}",
            attribution.module
        )));
    }
    if attribution.target != target.name {
        return Err(bad(format!(
            "attribution names target {:?} but the commit is for {:?}",
            attribution.target, target.name
        )));
    }
    if attribution.entries.is_empty() {
        return Err(bad(format!(
            "attribution update for module {module:?} maps nothing"
        )));
    }
    for entry in &attribution.entries {
        if entry.whole_prompt {
            if prompt_body_lines == 0 {
                return Err(bad(format!(
                    "attribution entry for {:?} claims the whole prompt body, but the normalized body of module {module:?} has no lines",
                    entry.file
                )));
            }
        } else {
            if entry.prompt_start == 0 || entry.prompt_start > entry.prompt_end {
                return Err(bad(format!(
                    "attribution entry for {:?} has an empty prompt range {}-{}",
                    entry.file, entry.prompt_start, entry.prompt_end
                )));
            }
            if entry.prompt_end > prompt_body_lines {
                return Err(bad(format!(
                    "attribution entry for {:?} names prompt lines {}-{} but the body has {} lines",
                    entry.file, entry.prompt_start, entry.prompt_end, prompt_body_lines
                )));
            }
        }
        let Some(file) = &entry.file else {
            continue;
        };
        if !is_under(file, root) || !is_owned_path(target, root, file) {
            return Err(bad(format!(
                "attribution entry names {file:?}, which is not an owned output of the crate {root:?}"
            )));
        }
        let Some(bytes) = candidate_files.get(file) else {
            return Err(bad(format!(
                "attribution entry names {file:?}, which the candidate does not contain"
            )));
        };
        let lines = line_count(&String::from_utf8_lossy(bytes));
        if entry.whole_file {
            if lines == 0 {
                return Err(bad(format!(
                    "attribution entry claims the whole of {file:?}, which has no lines"
                )));
            }
            continue;
        }
        if entry.line_start == 0 || entry.line_start > entry.line_end {
            return Err(bad(format!(
                "attribution entry for {file:?} has an empty code range {}-{}",
                entry.line_start, entry.line_end
            )));
        }
        if entry.line_end > lines {
            return Err(bad(format!(
                "attribution entry names {file:?} lines {}-{} but the file has {} lines",
                entry.line_start, entry.line_end, lines
            )));
        }
    }
    Ok(())
}
