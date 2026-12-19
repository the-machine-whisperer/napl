//! The merge base in a DAG of named nodes (01 section 8.2 item 1).

use std::collections::BTreeSet;

/// How two nodes relate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relation {
    /// The two names are one node.
    Same,
    /// Theirs is an ancestor of ours.
    UpToDate,
    /// Ours is an ancestor of theirs.
    FastForward,
    /// Neither descends from the other; `bases` are the lowest common
    /// ancestors, sorted, empty when the two share no history.
    Diverged { bases: Vec<String> },
}

/// Every node reachable from `start` through `parents_of`, `start` included.
pub fn ancestors(start: &str, parents_of: &mut dyn FnMut(&str) -> Vec<String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = vec![start.to_string()];
    while let Some(current) = queue.pop() {
        if seen.insert(current.clone()) {
            queue.extend(parents_of(&current));
        }
    }
    seen
}

/// Relate two nodes and, when they diverged, find their lowest common
/// ancestors: the common ancestors that are no other common ancestor's parent.
pub fn relate(ours: &str, theirs: &str, parents_of: &mut dyn FnMut(&str) -> Vec<String>) -> Relation {
    if ours == theirs {
        return Relation::Same;
    }
    let ours_anc = ancestors(ours, parents_of);
    if ours_anc.contains(theirs) {
        return Relation::UpToDate;
    }
    let theirs_anc = ancestors(theirs, parents_of);
    if theirs_anc.contains(ours) {
        return Relation::FastForward;
    }
    let common: BTreeSet<&String> = ours_anc.intersection(&theirs_anc).collect();
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for node in &common {
        covered.extend(parents_of(node));
    }
    let bases = common
        .into_iter()
        .filter(|node| !covered.contains(*node))
        .cloned()
        .collect();
    Relation::Diverged { bases }
}
