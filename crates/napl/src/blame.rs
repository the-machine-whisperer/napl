//! Derived line ancestry: blame by canonical replay.
//!
//! Blame is not stored. It is replayed from the accepted patches in causal
//! order: a line that survives a transition unchanged keeps the ancestry it
//! already had, and a line the transition wrote is attributed to that
//! transition. A whole-file rewrite therefore blames the rewriting transition
//! for every line, which is honestly coarse rather than falsely precise.
//!
//! A covered file has no accepted patches, because its code is the user's. Its
//! blame is the sentences that claim its lines now.

use serde_json::{json, Value};

use crate::kinds::ModuleKind;
use crate::reanchor::Tracked;
use crate::textdiff::{diff_lines, lines, Edit};

/// One revision of a file, as one accepted transition left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    /// The transition that produced this content.
    pub transition: String,
    /// The file's full content after that transition.
    pub content: String,
}

/// One line of the final content, with the transition that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    /// 1-based line number in the final content.
    pub line: usize,
    pub transition: String,
    pub text: String,
}

/// Replay a path's revisions into per-line ancestry.
pub fn blame(revisions: &[Revision]) -> Vec<BlameLine> {
    let mut current: Vec<String> = Vec::new();
    let mut owners: Vec<String> = Vec::new();
    for revision in revisions {
        let next = lines(&revision.content);
        let mut next_owners: Vec<String> = Vec::with_capacity(next.len());
        for edit in diff_lines(&current, &next) {
            match edit {
                Edit::Keep(old_index, _) => next_owners.push(owners[old_index].clone()),
                Edit::Insert(_) => next_owners.push(revision.transition.clone()),
                Edit::Delete(_) => {}
            }
        }
        current = next;
        owners = next_owners;
    }
    current
        .into_iter()
        .zip(owners)
        .enumerate()
        .map(|(index, (text, transition))| BlameLine {
            line: index + 1,
            transition,
            text,
        })
        .collect()
}

/// The canonical JSON body of a blame report.
pub fn blame_json(path: &str, lines: &[BlameLine]) -> Value {
    let entries: Vec<Value> = lines
        .iter()
        .map(|line| {
            json!({
                "line": line.line as u64,
                "text": line.text,
                "transition": line.transition,
            })
        })
        .collect();
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "lines": entries,
        "path": path,
        "tracked": true,
    })
}

/// The canonical JSON body of a blame report over a covered file.
///
/// The code is the user's and no transition wrote it, so a line answers with the
/// sentences that claim it rather than with a transition. The lines are the
/// working tree's, because the store holds no bytes to blame. `claims` pairs each
/// placed claim with its row, already in line order.
pub fn covered_json(
    path: &str,
    modules: &[String],
    text: &str,
    claims: &[(Tracked, Value)],
) -> Value {
    let entries: Vec<Value> = text
        .lines()
        .enumerate()
        .map(|(index, text)| {
            let line = index as u32 + 1;
            let sentences: Vec<&Value> = claims
                .iter()
                .filter(|(place, _)| {
                    place
                        .lines
                        .is_none_or(|(first, last)| first <= line && line <= last)
                })
                .map(|(_, row)| &row["sentence"])
                .collect();
            json!({"line": line, "sentences": sentences, "text": text})
        })
        .collect();
    json!({
        "claims": claims.iter().map(|(_, row)| row).collect::<Vec<&Value>>(),
        "contractVersion": crate::version::CONTRACT_VERSION,
        "kind": ModuleKind::Anchored.as_str(),
        "lines": entries,
        "modules": modules,
        "path": path,
        "tracked": true,
    })
}

/// The answer for a path no committed module owns: an honest success shape that
/// says so, naming the absent baseline, rather than an empty ancestry a reader
/// would take for a file that exists and was never written.
pub fn untracked_json(path: &str, reason: &str) -> Value {
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "path": path,
        "reason": reason,
        "tracked": false,
    })
}
