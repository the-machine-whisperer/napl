use std::collections::BTreeSet;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use crate::canon::json_hash;
use crate::error::Result;
use crate::objects::snapshot_migrations;
use crate::store_view::{get_json, ObjectSource};
use crate::version::CONTRACT_VERSION;

pub const MIGRATED_FROM: u32 = CONTRACT_VERSION - 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreContract {
    pub version: u32,
    from: BTreeSet<u32>,
    equivalences: BTreeSet<[String; 4]>,
}

pub fn snapshot_contract(source: &dyn ObjectSource, snapshot: &str) -> Result<u32> {
    let recorded = get_json(source, snapshot, ObjectKind::Snapshot)?["contractVersion"].as_u64();
    Ok(match recorded {
        Some(version) if version >= u64::from(CONTRACT_VERSION) => CONTRACT_VERSION,
        _ => MIGRATED_FROM,
    })
}

pub fn contract_at(source: &dyn ObjectSource, snapshot: Option<&str>) -> Result<StoreContract> {
    let mut contract = StoreContract {
        version: CONTRACT_VERSION,
        from: BTreeSet::new(),
        equivalences: BTreeSet::new(),
    };
    let Some(snapshot) = snapshot else {
        return Ok(contract);
    };
    contract.version = snapshot_contract(source, snapshot)?;
    for name in snapshot_migrations(source, snapshot)? {
        let migration = get_json(source, &name, ObjectKind::Migration)?;
        contract
            .from
            .extend(migration["from"].as_u64().map(|version| version as u32));
        for entry in migration["equivalences"].as_array().into_iter().flatten() {
            let text = |key: &str| entry[key].as_str().unwrap_or_default().to_string();
            contract.equivalences.insert([
                text("target"),
                text("module"),
                text("oldInputKey"),
                text("newInputKey"),
            ]);
        }
    }
    Ok(contract)
}

pub fn manifest_under(manifest: &Value, version: u32) -> Value {
    let mut under = manifest.clone();
    under["contractVersion"] = json!(version);
    under
}

pub fn key_under(manifest: &Value, version: u32) -> String {
    json_hash(ObjectKind::Blob, &manifest_under(manifest, version))
}

impl StoreContract {
    pub fn input_key(&self, manifest: &Value) -> String {
        key_under(manifest, self.version)
    }

    pub fn accepts(&self, recorded: u64) -> bool {
        recorded == u64::from(self.version)
            || self
                .from
                .iter()
                .any(|version| u64::from(*version) == recorded)
    }

    pub fn versions(&self) -> impl Iterator<Item = u32> + '_ {
        std::iter::once(self.version).chain(self.from.iter().copied())
    }

    pub fn stands(&self, target: &str, module: &str, committed: &str, manifest: &Value) -> bool {
        let current = self.input_key(manifest);
        let pair = [target, module, committed, &current].map(str::to_string);
        self.equivalences.contains(&pair)
            || self
                .versions()
                .any(|version| key_under(manifest, version) == committed)
    }
}

pub fn workspace_contract(workspace: &std::path::Path) -> Option<u32> {
    let store = crate::disk::open(workspace);
    let head = store.head().ok()??;
    snapshot_contract(&store, &head).ok()
}
