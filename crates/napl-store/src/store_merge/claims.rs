//! Attribution after a merge (01 section 8.2 item 6): the union of both sides'
//! claims, re-validated against the merged text.

use std::collections::BTreeSet;

use super::engine::Modules;
use super::segment::{atoms_of, sentences_of};

/// One attribution claim: a sentence of a module claims a code range.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Claim {
    pub module: String,
    pub sentence: String,
    pub range: String,
}

/// The claims that survive a merge and the claims it dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimMerge {
    pub kept: Vec<Claim>,
    pub dropped: Vec<Claim>,
}

fn sentence_set(source: &str) -> BTreeSet<String> {
    atoms_of(source)
        .iter()
        .flat_map(|atom| sentences_of(&atom.text))
        .collect()
}

/// Take the union of both sides' claims and keep each whose sentence is a
/// sentence of the merged module's source; every other claim is dropped and
/// reported. Two sentences claiming one range are both kept.
pub fn merge_claims(merged: &Modules, ours: &[Claim], theirs: &[Claim]) -> ClaimMerge {
    let union: BTreeSet<&Claim> = ours.iter().chain(theirs.iter()).collect();
    let mut kept: Vec<Claim> = Vec::new();
    let mut dropped: Vec<Claim> = Vec::new();
    let mut sentences: std::collections::BTreeMap<&str, BTreeSet<String>> = std::collections::BTreeMap::new();
    for claim in union {
        let present = match merged.get(&claim.module) {
            Some(module) => sentences
                .entry(claim.module.as_str())
                .or_insert_with(|| sentence_set(&module.source))
                .contains(&claim.sentence),
            None => false,
        };
        if present {
            kept.push(claim.clone());
        } else {
            dropped.push(claim.clone());
        }
    }
    ClaimMerge { kept, dropped }
}
