use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use napl_store::store_io::publish_object;
use serde_json::{json, Map, Value};

use crate::closure::{head_of, local_loader, relate, walk, Closure, Gaps};
use crate::outcome::{integrity, object, Result};
use crate::remote::Remote;
use crate::workspace::Workspace;

pub struct Fetched {
    pub closure: Closure,
    pub remote_only: BTreeSet<String>,
}

pub fn fetch(remote: &Remote<'_>, store: &Path, root: &str) -> Result<Fetched> {
    let downloaded: RefCell<BTreeSet<String>> = RefCell::new(BTreeSet::new());
    let mut local = local_loader(store);
    let closure = walk(
        &[root.to_string()],
        &mut |name| {
            if let Some(bytes) = local(name)? {
                return Ok(Some(bytes));
            }
            let bytes = remote.fetch(name)?;
            if bytes.is_some() {
                downloaded.borrow_mut().insert(name.to_string());
            }
            Ok(bytes)
        },
        Gaps::Fail,
    )?;
    Ok(Fetched {
        closure,
        remote_only: downloaded.into_inner(),
    })
}

pub fn publish(store: &Path, fetched: &Fetched) -> Result<usize> {
    let mut written = 0;
    for found in &fetched.closure.objects {
        if !fetched.remote_only.contains(&found.name) {
            continue;
        }
        let Some(kind) = ObjectKind::from_wire(&found.kind) else {
            return Err(integrity(format!(
                "the server sent a {} object this store cannot hold",
                found.kind
            )));
        };
        let token = format!("sync-{}-{}", std::process::id(), found.name);
        publish_object(store, kind, found.payload(), &token)
            .map_err(|error| integrity(error.to_string()))?;
        written += 1;
    }
    Ok(written)
}

pub fn pull(
    workspace: &Workspace,
    remote: &Remote<'_>,
) -> Result<(&'static str, Map<String, Value>)> {
    let branch = workspace.branch()?;
    let store = workspace.store();
    let local = head_of(&store)?;
    let hosted = remote.get_ref(&format!("branches/{branch}"))?;
    let fetched = match &hosted {
        Some(value) if local.as_ref() != Some(value) => {
            publish(&store, &fetch(remote, &store, value)?)?
        }
        _ => 0,
    };
    let relation = relate(
        local.as_deref(),
        hosted.as_deref(),
        &mut local_loader(&store),
    )?;
    workspace.write_sync_state(
        &branch,
        local.as_deref(),
        hosted.as_deref(),
        relation.as_str(),
    )?;
    let body = object(json!({
        "branch": branch,
        "local": local,
        "remote": hosted,
        "relation": relation.as_str(),
        "fetched": fetched,
    }));
    Ok((if fetched > 0 { "pulled" } else { "up-to-date" }, body))
}
