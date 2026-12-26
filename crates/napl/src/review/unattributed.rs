use std::collections::BTreeSet;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::event_store::links;
use crate::kinds::ModuleKind;
use crate::workspace::{covered_files, discover_sources};

const GAP: &str = "unattributed-change";
const NAMED_PATHS: usize = 10;

fn modified_millis(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn covered_staged(workspace: &Path, staged: &BTreeSet<String>) -> Vec<String> {
    let Ok(sources) = discover_sources(workspace) else {
        return Vec::new();
    };
    let covered: BTreeSet<String> = sources
        .iter()
        .filter(|source| source.kind == ModuleKind::Anchored)
        .filter_map(|source| covered_files(workspace, &source.covers).ok())
        .flat_map(|files| files.into_keys())
        .collect();
    staged.intersection(&covered).cloned().collect()
}

fn unlisted_changes(workspace: &Path, staged: &BTreeSet<String>) -> Vec<String> {
    let candidates = covered_staged(workspace, staged);
    if candidates.is_empty() {
        return Vec::new();
    }
    let Ok(activity) = links::harness_activity(workspace) else {
        return Vec::new();
    };
    candidates
        .into_iter()
        .filter(|path| !activity.edited_paths.contains(path))
        .filter(|path| {
            modified_millis(&workspace.join(path)).is_some_and(|changed| {
                activity
                    .spans
                    .iter()
                    .any(|(first, last)| *first <= changed && changed <= *last)
            })
        })
        .collect()
}

pub fn signal(workspace: &Path, staged: &BTreeSet<String>) -> std::io::Result<()> {
    let paths = unlisted_changes(workspace, staged);
    if paths.is_empty() {
        return Ok(());
    }
    let named: Vec<&str> = paths.iter().take(NAMED_PATHS).map(String::as_str).collect();
    let detail = format!(
        "{} covered file(s) changed during a harness session and no prompt event lists them: {}",
        paths.len(),
        named.join(", ")
    );
    let known = links::capture_gaps(workspace)?
        .iter()
        .any(|gap| gap["reason"] == GAP && gap["detail"] == detail.as_str());
    if known {
        return Ok(());
    }
    links::record_gap(workspace, GAP, &detail)
}
