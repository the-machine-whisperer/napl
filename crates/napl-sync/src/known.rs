use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use napl_store::store_hash::ObjectKind;

use crate::closure::Load;
use crate::objects::{self, edges, walked_by_server, Need, Object};
use crate::outcome::Result;
use crate::records;

pub type AtHand<'a> = BTreeMap<&'a str, &'a Object>;

#[derive(Debug, Default)]
pub struct Known {
    pub reached: BTreeSet<String>,
    pub held: BTreeSet<String>,
    pub swapped: BTreeSet<String>,
}

pub struct Evidence<'a> {
    pub hosted: Vec<String>,
    pub listed: BTreeSet<String>,
    pub remembered: &'a BTreeSet<String>,
    pub roots: Vec<String>,
    pub filed: BTreeSet<String>,
}

fn find<'a>(
    name: &str,
    at_hand: &AtHand<'a>,
    load: &mut Load<'_>,
) -> Result<Option<Cow<'a, Object>>> {
    if let Some(found) = at_hand.get(name) {
        return Ok(Some(Cow::Borrowed(*found)));
    }
    load(name)?
        .map(|bytes| objects::parse(name, bytes).map(Cow::Owned))
        .transpose()
}

fn follow(
    seen: &mut BTreeSet<String>,
    mut queue: Vec<String>,
    at_hand: &AtHand<'_>,
    load: &mut Load<'_>,
    below: fn(&Object) -> Result<Vec<String>>,
    admits: impl Fn(&str) -> bool,
) -> Result<()> {
    while let Some(name) = queue.pop() {
        let Some(found) = find(&name, at_hand, load)? else {
            continue;
        };
        for child in below(&found)? {
            if admits(&child) && seen.insert(child.clone()) {
                queue.push(child);
            }
        }
    }
    Ok(())
}

fn hung_below(object: &Object) -> Result<Vec<String>> {
    if object.kind != ObjectKind::ModuleState {
        return records::edges_of(object);
    }
    Ok(edges(object)?
        .into_iter()
        .filter(|edge| edge.need == Need::Attribution)
        .map(|edge| edge.name)
        .collect())
}

fn walk_on(
    seen: &mut BTreeSet<String>,
    roots: Vec<String>,
    at_hand: &AtHand<'_>,
    load: &mut Load<'_>,
) -> Result<()> {
    let queue = roots
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .collect();
    follow(seen, queue, at_hand, load, walked_by_server, |_| true)
}

pub fn knowledge(
    evidence: Evidence<'_>,
    at_hand: &AtHand<'_>,
    load: &mut Load<'_>,
) -> Result<Known> {
    let mut reached = BTreeSet::new();
    walk_on(&mut reached, evidence.hosted, at_hand, load)?;
    let mut swapped = reached.clone();
    walk_on(&mut swapped, evidence.roots, at_hand, load)?;
    let mut held: BTreeSet<String> = reached.union(&evidence.listed).cloned().collect();
    if !evidence.remembered.is_empty() {
        let from = held.iter().cloned().collect();
        follow(&mut held, from, at_hand, load, hung_below, |name| {
            evidence.remembered.contains(name)
                && !swapped.contains(name)
                && !evidence.filed.contains(name)
        })?;
    }
    Ok(Known {
        reached,
        held,
        swapped,
    })
}
