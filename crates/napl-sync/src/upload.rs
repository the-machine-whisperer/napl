use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::objects::Object;
use crate::outcome::{Failure, Result};
use crate::remote::{Limits, Parcel, Remote};

pub fn forbidden(failure: &Failure) -> bool {
    failure.extra.get("serverOutcome") == Some(&json!("forbidden"))
}

fn packed<'a>(parcels: Vec<Parcel<'a>>, limits: Limits) -> Vec<Vec<Parcel<'a>>> {
    let mut seen = BTreeSet::new();
    let mut batches: Vec<Vec<Parcel<'a>>> = Vec::new();
    let mut filled = 0;
    for parcel in parcels {
        if parcel.size() > limits.bytes || !seen.insert(parcel.object.name.as_str()) {
            continue;
        }
        match batches.last_mut() {
            Some(batch)
                if batch.len() < limits.objects && filled + parcel.size() <= limits.bytes =>
            {
                batch.push(parcel);
                filled += parcel.size();
            }
            _ => {
                batches.push(vec![parcel]);
                filled = parcel.size();
            }
        }
    }
    batches
}

pub struct Uploads<'r, 's> {
    remote: &'r Remote<'s>,
    answered: BTreeMap<String, Result<()>>,
    accepted: RefCell<BTreeSet<String>>,
    lost: Option<Failure>,
}

impl<'r, 's> Uploads<'r, 's> {
    pub fn ahead(
        remote: &'r Remote<'s>,
        limits: Option<Limits>,
        parcels: Vec<Parcel<'_>>,
    ) -> Result<Uploads<'r, 's>> {
        let mut answered = BTreeMap::new();
        let mut lost = None;
        for batch in limits.map_or_else(Vec::new, |limits| packed(parcels, limits)) {
            let answers = match remote.batch(&batch) {
                Ok(answers) => answers,
                Err(failure) => {
                    lost = Some(failure);
                    break;
                }
            };
            let stop = answers.len() < batch.len()
                || answers
                    .iter()
                    .any(|answer| answer.as_ref().is_err_and(|failure| !forbidden(failure)));
            answered.extend(
                batch
                    .iter()
                    .map(|parcel| parcel.object.name.clone())
                    .zip(answers),
            );
            if stop {
                break;
            }
        }
        let accepted = answered
            .iter()
            .filter(|(_, answer)| answer.is_ok())
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Uploads {
            remote,
            answered,
            accepted: RefCell::new(accepted),
            lost,
        })
    }

    pub fn lost(&self) -> Result<()> {
        self.lost.clone().map_or(Ok(()), Err)
    }

    pub fn send(&self, object: &Object, relayed: bool) -> Result<()> {
        let done = match self.answered.get(&object.name) {
            Some(done) => done.clone(),
            None if relayed => self.remote.relay(object),
            None => self.remote.put(object),
        };
        if done.is_ok() {
            self.accepted.borrow_mut().insert(object.name.clone());
        }
        done
    }

    pub fn accepted(&self, name: &str) -> bool {
        self.accepted.borrow().contains(name)
    }

    pub fn into_accepted(self) -> BTreeSet<String> {
        self.accepted.into_inner()
    }
}
