use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::layout::{make_dirs, segments_dir, workspaces_dir, write_private_atomic};
use super::links::{self, PromptEvent};
use super::{indexer, reader, ulid};
use crate::canon::canonical_bytes;
use crate::digest::preview;
use crate::{git, proposals, scrub};

pub const IDENTITY: &str = "napl-repository";
pub const RECORD: &str = "checkout.json";
pub const GONE_GAP: &str = "checkout-gone";
const OPEN_LIST: &str = "; open: ";
const IDENTITY_BYTES: usize = 16;
const PREVIEWS: usize = 5;
const PREVIEW_CHARS: usize = 80;
const RECENT_SEGMENTS: usize = 2000;

struct Checkout {
    root: String,
    repository: String,
    at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other {
    pub root: String,
    pub drafts: usize,
    pub prompts: usize,
}

impl Checkout {
    fn top(&self) -> PathBuf {
        let below = Path::new(&self.at).components().count();
        let root = Path::new(&self.root);
        root.ancestors().nth(below).unwrap_or(root).to_path_buf()
    }

    fn gone(&self) -> bool {
        matches!(self.top().try_exists(), Ok(false))
    }
}

fn identity_in(common: &Path) -> Option<String> {
    let text = fs::read_to_string(common.join(IDENTITY)).ok()?;
    let id = text.trim();
    (id.len() == IDENTITY_BYTES * 2 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| id.to_string())
}

fn create_identity(common: &Path) -> io::Result<()> {
    let id: String = ulid::random_bytes(IDENTITY_BYTES)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    links::publish_once(&common.join(IDENTITY), id.as_bytes())
}

fn here(workspace: &Path, create: bool) -> io::Result<Option<Checkout>> {
    let root = links::canonical(workspace);
    let (Some(common), Some(top)) = (git::common_git_dir(&root), git::enclosing_repository(&root))
    else {
        return Ok(None);
    };
    if create && identity_in(&common).is_none() {
        create_identity(&common)?;
    }
    let (Some(repository), Some(name), Ok(at)) =
        (identity_in(&common), root.to_str(), root.strip_prefix(&top))
    else {
        return Ok(None);
    };
    Ok(Some(Checkout {
        root: name.to_string(),
        repository,
        at: at.to_string_lossy().into_owned(),
    }))
}

fn record_in(data: &Path) -> Option<Checkout> {
    let value: Value = serde_json::from_slice(&fs::read(data.join(RECORD)).ok()?).ok()?;
    if value["v"] != 1 {
        return None;
    }
    Some(Checkout {
        root: value["root"].as_str()?.to_string(),
        repository: value["repository"].as_str()?.to_string(),
        at: value["at"].as_str().unwrap_or_default().to_string(),
    })
}

fn write_record(data: &Path, checkout: &Checkout) -> io::Result<()> {
    let mut value = json!({"v": 1, "root": checkout.root, "repository": checkout.repository});
    if !checkout.at.is_empty() {
        value["at"] = json!(checkout.at);
    }
    let bytes = canonical_bytes(&value);
    let target = data.join(RECORD);
    if fs::read(&target).is_ok_and(|held| held == bytes) {
        return Ok(());
    }
    make_dirs(data)?;
    write_private_atomic(&target, &bytes)
}

fn siblings(here: &Checkout, own: &Path) -> Vec<(PathBuf, Checkout)> {
    let Some(entries) =
        crate::hook::data_home().and_then(|home| fs::read_dir(workspaces_dir(&home)).ok())
    else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let dir = entry.ok()?.path();
            let record = record_in(&dir)?;
            let same = record.repository == here.repository && record.at == here.at;
            (same && record.root != here.root && dir != own).then_some((dir, record))
        })
        .collect()
}

pub fn register(workspace: &Path) -> io::Result<()> {
    let Some(checkout) = here(workspace, true)? else {
        return Ok(());
    };
    write_record(&links::data_dir(workspace)?, &checkout)
}

pub fn arrive(workspace: &Path) -> io::Result<()> {
    register(workspace)?;
    let Some(checkout) = here(workspace, false)? else {
        return Ok(());
    };
    let own = links::data_dir(workspace)?;
    siblings(&checkout, &own)
        .into_iter()
        .filter(|(_, sibling)| sibling.gone())
        .map(|(dir, _)| adopt(workspace, &own, &dir))
        .fold(Ok(()), io::Result::and)
}

fn adopt(workspace: &Path, own: &Path, dir: &Path) -> io::Result<()> {
    let Ok(_lock) = indexer::acquire(dir) else {
        return Ok(());
    };
    let Some(gone) = record_in(dir) else {
        return Ok(());
    };
    let drafts = proposals::waiting_in(dir).len();
    let scan = reader::scan(&segments_dir(dir))?;
    let left = links::undecided(&scan.records);
    let mut reports: Vec<(&str, String)> = links::gaps_of(&scan)
        .iter()
        .filter(|gap| gap["reason"] == GONE_GAP)
        .filter_map(|gap| Some((GONE_GAP, gap["detail"].as_str()?.to_string())))
        .collect();
    if drafts + left.open.len() + left.aside.len() > 0 {
        let what = describe(workspace, &gone.root, drafts, &left.open, left.aside.len());
        reports.push((GONE_GAP, what));
    }
    links::record_gaps(workspace, &reports)?;
    proposals::adopt(dir, own)?;
    fs::remove_file(dir.join(RECORD))
}

fn describe(
    workspace: &Path,
    root: &str,
    drafts: usize,
    open: &[PromptEvent],
    aside: usize,
) -> String {
    let mut what = format!(
        "the checkout {root} is gone: {drafts} waiting draft(s) taken over, {} prompt(s) left open, {aside} set aside",
        open.len()
    );
    let previews: Vec<String> = open
        .iter()
        .rev()
        .take(PREVIEWS)
        .map(|event| format!("\"{}\"", preview(workspace, &event.prompt, PREVIEW_CHARS)))
        .collect();
    if !previews.is_empty() {
        what.push_str(OPEN_LIST);
        what.push_str(&previews.join(", "));
    }
    what
}

pub fn shown(workspace: &Path, mut gap: Value) -> Value {
    let quoting = (gap["reason"] == GONE_GAP)
        .then(|| gap["detail"].as_str()?.split_once(OPEN_LIST))
        .flatten();
    if let Some((head, list)) = quoting {
        let list = scrub::preview(workspace, list)
            .map_or_else(|| scrub::PREVIEW_WITHHELD.to_string(), |head| head.text);
        gap["detail"] = Value::String(format!("{head}{OPEN_LIST}{list}"));
    }
    gap
}

pub fn others(workspace: &Path) -> Vec<Other> {
    let (Ok(Some(checkout)), Ok(own)) = (here(workspace, false), links::data_dir(workspace)) else {
        return Vec::new();
    };
    let mut found: Vec<Other> = siblings(&checkout, &own)
        .into_iter()
        .filter(|(_, sibling)| !sibling.gone())
        .filter_map(|(dir, sibling)| {
            let drafts = proposals::waiting_in(&dir).len();
            let records = reader::scan_newest(&segments_dir(&dir), Some(RECENT_SEGMENTS));
            let prompts = records.map_or(0, |scan| links::undecided(&scan.records).open.len());
            (drafts + prompts > 0).then_some(Other {
                root: sibling.root,
                drafts,
                prompts,
            })
        })
        .collect();
    found.sort_by(|left, right| left.root.cmp(&right.root));
    found
}
