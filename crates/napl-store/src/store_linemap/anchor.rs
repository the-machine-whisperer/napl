use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::align::Alignment;
use super::fingerprint::{weight_of, LineMap};

const RENAME_MINIMUM_PERCENT: u64 = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub id: String,
    pub file: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spot {
    pub file: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub id: String,
    pub spot: Option<Spot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub placements: Vec<Placement>,
    pub uncovered: Vec<Spot>,
}

struct Pair {
    target: String,
    alignment: Alignment,
}

pub fn similarity_percent(old: &LineMap, new: &LineMap) -> u64 {
    let mut counts: HashMap<u32, (u64, u64)> = HashMap::new();
    for print in &old.prints {
        counts.entry(*print).or_default().0 += 1;
    }
    for print in &new.prints {
        counts.entry(*print).or_default().1 += 1;
    }
    let mut common = 0u64;
    for (print, (in_old, in_new)) in &counts {
        common += in_old.min(in_new) * weight_of(*print);
    }
    let total_old: u64 = old.prints.iter().map(|print| weight_of(*print)).sum();
    let total_new: u64 = new.prints.iter().map(|print| weight_of(*print)).sum();
    let largest = total_old.max(total_new);
    if largest == 0 {
        return 100;
    }
    common * 100 / largest
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn rename_target<'a>(
    source: &str,
    old: &LineMap,
    candidates: &[(&'a String, &LineMap)],
) -> Option<&'a String> {
    let mut best: Option<(u64, bool, &'a String)> = None;
    for (path, map) in candidates {
        let score = similarity_percent(old, map);
        if score < RENAME_MINIMUM_PERCENT {
            continue;
        }
        let same_name = basename(path) == basename(source);
        let better = match &best {
            None => true,
            Some((best_score, best_same, _)) => {
                score > *best_score || (score == *best_score && same_name && !*best_same)
            }
        };
        if better {
            best = Some((score, same_name, path));
        }
    }
    best.map(|(_, _, path)| path)
}

fn pair_files(
    before: &BTreeMap<String, LineMap>,
    after: &BTreeMap<String, LineMap>,
    before_names: &BTreeSet<String>,
    claim_files: &BTreeSet<&String>,
) -> BTreeMap<String, Pair> {
    let added: Vec<(&String, &LineMap)> = after
        .iter()
        .filter(|(path, _)| !before_names.contains(*path))
        .collect();
    let mut pairs = BTreeMap::new();
    for file in claim_files {
        let Some(old) = before.get(*file) else {
            continue;
        };
        let target = match after.get(*file) {
            Some(_) => Some((*file).clone()),
            None => rename_target(file, old, &added).cloned(),
        };
        let Some(target) = target else {
            continue;
        };
        let Some(new) = after.get(&target) else {
            continue;
        };
        let alignment = Alignment::between(old, new);
        pairs.insert((*file).clone(), Pair { target, alignment });
    }
    pairs
}

fn format_commit(
    before: &BTreeMap<String, LineMap>,
    after: &BTreeMap<String, LineMap>,
    pairs: &BTreeMap<String, Pair>,
    claim_files: &BTreeSet<&String>,
) -> Option<BTreeMap<String, HashMap<usize, usize>>> {
    let mut targets = BTreeMap::new();
    let mut any_change = false;
    for file in claim_files {
        let pair = pairs.get(*file)?;
        if pair.target != **file {
            return None;
        }
        let old = before.get(*file)?;
        let new = after.get(&pair.target)?;
        any_change |= !pair.alignment.changes.is_empty();
        targets.insert((*file).clone(), pair.alignment.format_targets(old, new)?);
    }
    any_change.then_some(targets)
}

fn place(
    claim: &Claim,
    pair: &Pair,
    old_len: usize,
    format: Option<&HashMap<usize, usize>>,
) -> Option<Spot> {
    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    let from = claim.start.max(1);
    let to = claim.end.min(old_len);
    for line in from..=to {
        let index = line - 1;
        let mapped = pair.alignment.old_to_new[index]
            .or_else(|| format.and_then(|targets| targets.get(&index).copied()));
        if let Some(target) = mapped {
            first = Some(first.map_or(target, |current| current.min(target)));
            last = Some(last.map_or(target, |current| current.max(target)));
        }
    }
    Some(Spot {
        file: pair.target.clone(),
        start: first? + 1,
        end: last? + 1,
    })
}

fn uncovered_spots(pairs: &BTreeMap<String, Pair>, placements: &[Placement]) -> Vec<Spot> {
    let mut covered: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
    for placement in placements {
        if let Some(spot) = &placement.spot {
            covered
                .entry(spot.file.as_str())
                .or_default()
                .push((spot.start, spot.end));
        }
    }
    let targets: BTreeSet<&String> = pairs.values().map(|pair| &pair.target).collect();
    let mut spots = Vec::new();
    for target in targets {
        let Some(pair) = pairs.values().find(|pair| &pair.target == target) else {
            continue;
        };
        let ranges = covered.get(target.as_str());
        let mut run: Option<(usize, usize)> = None;
        for (index, changed) in pair.alignment.new_changed.iter().enumerate() {
            let line = index + 1;
            let open = *changed
                && !ranges.is_some_and(|ranges| {
                    ranges
                        .iter()
                        .any(|(start, end)| *start <= line && line <= *end)
                });
            let extends = matches!(run, Some((_, end)) if end + 1 == line);
            if open && extends {
                if let Some((_, end)) = run.as_mut() {
                    *end = line;
                }
            } else {
                push_run(&mut spots, target, run.take());
                if open {
                    run = Some((line, line));
                }
            }
        }
        push_run(&mut spots, target, run.take());
    }
    spots
}

fn push_run(spots: &mut Vec<Spot>, file: &str, run: Option<(usize, usize)>) {
    if let Some((start, end)) = run {
        spots.push(Spot {
            file: file.to_string(),
            start,
            end,
        });
    }
}

pub fn reanchor(
    before: &BTreeMap<String, LineMap>,
    after: &BTreeMap<String, LineMap>,
    before_names: &BTreeSet<String>,
    claims: &[Claim],
    want_uncovered: bool,
) -> Answer {
    let claim_files: BTreeSet<&String> = claims.iter().map(|claim| &claim.file).collect();
    let pairs = pair_files(before, after, before_names, &claim_files);
    let format = format_commit(before, after, &pairs, &claim_files);
    let placements: Vec<Placement> = claims
        .iter()
        .map(|claim| {
            let spot = pairs.get(&claim.file).and_then(|pair| {
                let old_len = before.get(&claim.file).map_or(0, LineMap::len);
                let targets = format.as_ref().and_then(|all| all.get(&claim.file));
                place(claim, pair, old_len, targets)
            });
            Placement {
                id: claim.id.clone(),
                spot,
            }
        })
        .collect();
    let uncovered = if want_uncovered {
        uncovered_spots(&pairs, &placements)
    } else {
        Vec::new()
    };
    Answer {
        placements,
        uncovered,
    }
}
