use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::json;

use crate::closure::{local_loader, walk, Closure, Gaps};
use crate::filter::Filter;
use crate::http::Payload;
use crate::objects::{is_hash, Object};
use crate::outcome::{Failure, Result};
use crate::push::{finding, refusal, relayed, within_limit};
use crate::records::rank;
use crate::remote::{CasOutcome, Limits, Parcel, Remote};
use crate::upload::{forbidden, Uploads};

type AtHand<'a> = BTreeMap<&'a str, &'a Object>;

/// What a push may send, for a server that no longer has some of it. Nothing
/// outside this is ever sent, whatever the server names.
pub struct Repair<'a, 's> {
    pub remote: &'a Remote<'s>,
    pub batch: Option<Limits>,
    pub filter: &'a Filter,
    pub own: &'a BTreeSet<String>,
    pub modules: &'a BTreeMap<String, String>,
    pub store: &'a Path,
    pub head: &'a str,
    pub closure: &'a Closure,
    pub beside: Vec<&'a Object>,
}

fn named_missing(failure: &Failure) -> Option<Vec<String>> {
    if failure.extra.get("serverOutcome") != Some(&json!("closure-missing")) {
        return None;
    }
    let named = failure.extra.get("missing")?.as_array()?;
    Some(
        named
            .iter()
            .filter_map(|name| name.as_str().filter(|name| is_hash(name)))
            .map(str::to_string)
            .collect(),
    )
}

fn told(mut failure: Failure, still: &[String], at_hand: &AtHand<'_>) -> Failure {
    let unheld: Vec<&str> = still
        .iter()
        .map(String::as_str)
        .filter(|name| !at_hand.contains_key(name))
        .collect();
    failure.detail = if unheld.is_empty() {
        format!(
            "the server still does not hold {}; push again",
            still.join(", ")
        )
    } else {
        format!(
            "the server does not hold {}, and this checkout has nothing to send for it; push from a checkout that holds it",
            unheld.join(", ")
        )
    };
    failure
}

impl Repair<'_, '_> {
    /// A compare-and-swap that is answered `closure-missing` sends the named
    /// objects this checkout holds, asked about or not, and is made once more.
    pub fn swap(
        &self,
        ref_name: &str,
        body: &Payload,
        sent: &mut BTreeSet<String>,
    ) -> Result<CasOutcome> {
        let first = self.remote.cas(ref_name, body);
        let Some(named) = first.as_ref().err().and_then(named_missing) else {
            return first;
        };
        let walked = if self.closure.names.contains(self.head) {
            Closure::default()
        } else {
            let roots = [self.head.to_string()];
            walk(&roots, &mut local_loader(self.store), Gaps::Skip)?
        };
        let at_hand: AtHand<'_> = walked
            .objects
            .iter()
            .chain(&self.closure.objects)
            .chain(self.beside.iter().copied())
            .map(|found| (found.name.as_str(), found))
            .collect();
        self.send(&named, &at_hand, sent)?;
        self.remote
            .cas(ref_name, body)
            .map_err(|failure| match named_missing(&failure) {
                Some(still) => told(failure, &still, &at_hand),
                None => failure,
            })
    }

    fn send(
        &self,
        named: &[String],
        at_hand: &AtHand<'_>,
        sent: &mut BTreeSet<String>,
    ) -> Result<()> {
        let mut found: Vec<&Object> = named
            .iter()
            .filter_map(|name| at_hand.get(name.as_str()).copied())
            .collect();
        found.sort_by_key(|object| rank(object.kind));
        refusal(
            found
                .iter()
                .filter_map(|object| finding(self.filter, object, self.modules))
                .collect(),
            "it was not sent",
        )?;
        found.iter().try_for_each(|object| within_limit(object))?;
        let parcels = found
            .iter()
            .map(|object| Parcel {
                object,
                relayed: relayed(object, self.own),
            })
            .collect();
        let uploads = Uploads::ahead(self.remote, self.batch, parcels)?;
        uploads.lost()?;
        for object in found {
            match uploads.send(object, relayed(object, self.own)) {
                Err(failure) if forbidden(&failure) => {}
                done => {
                    done?;
                    sent.insert(object.name.clone());
                }
            }
        }
        Ok(())
    }
}
