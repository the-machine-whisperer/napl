use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use napl_store::store_io::{
    acquire_lock, publish_object, read_object, release_lock, LockGuard, StoreIoError, PUBLISH_LOCK,
};
use serde_json::{json, Map, Value};

use crate::closure::{head_of, local_loader, relate, walk, Closure, Gaps};
use crate::contract::require_current;
use crate::outcome::{integrity, io_error, object, Result};
use crate::records;
use crate::remote::Remote;
use crate::workspace::Workspace;

const LOCK_ATTEMPTS: u32 = 3000;

const LOCK_RETRY: Duration = Duration::from_millis(10);

pub struct Fetched {
    pub closure: Closure,
    pub remote_only: BTreeSet<String>,
}

pub fn fetch(remote: &Remote<'_>, store: &Path, root: &str) -> Result<Fetched> {
    let downloaded: RefCell<BTreeSet<String>> = RefCell::new(BTreeSet::new());
    let gone: RefCell<Option<String>> = RefCell::new(None);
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
            } else {
                gone.replace(Some(name.to_string()));
            }
            Ok(bytes)
        },
        Gaps::Fail,
    )
    .map_err(|failure| match gone.borrow().as_deref() {
        Some(name) if failure.detail.contains(name) => integrity(format!(
            "object {name} is referenced but not stored: the server no longer has it; run `napl-sync push --recheck` in a checkout that holds it"
        )),
        _ => failure,
    })?;
    Ok(Fetched {
        closure,
        remote_only: downloaded.into_inner(),
    })
}

pub struct Publication(Option<LockGuard>);

impl Drop for Publication {
    fn drop(&mut self) {
        if let Some(guard) = self.0.take() {
            let _ = release_lock(guard);
        }
    }
}

pub fn hold_publication(store: &Path) -> Result<Publication> {
    let mut attempt = 1;
    loop {
        match acquire_lock(store, PUBLISH_LOCK, "", &process_is_alive) {
            Ok(guard) => return Ok(Publication(Some(guard))),
            Err(StoreIoError::Io(detail))
                if detail.starts_with("lock held:") && attempt < LOCK_ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(LOCK_RETRY);
            }
            Err(error) => return Err(io_error(store, &std::io::Error::other(error.to_string()))),
        }
    }
}

#[cfg(unix)]
fn process_is_alive(pid: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return true;
    };
    if pid == 0 || unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u64) -> bool {
    true
}

pub fn publish(store: &Path, fetched: &Fetched) -> Result<usize> {
    let mut written = 0;
    for found in &fetched.closure.objects {
        let arrived = fetched.remote_only.contains(&found.name);
        let held = !arrived && matches!(read_object(store, &found.name), Ok(Some(_)));
        if held {
            continue;
        }
        let token = format!("sync-{}-{}", std::process::id(), found.name);
        publish_object(store, found.kind, found.payload(), &token)
            .map_err(|error| integrity(error.to_string()))?;
        written += usize::from(arrived);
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
    if let Some(head) = &local {
        require_current(head, &mut local_loader(&store))?;
    }
    let (hosted, listed) = remote.ref_state(&format!("branches/{branch}"))?;
    let downloaded = match &hosted {
        Some(value) if local.as_ref() != Some(value) => Some(fetch(remote, &store, value)?),
        _ => None,
    };
    let arrived = records::download(remote, &store, &listed)?;
    let predicted = hosted
        .as_deref()
        .and_then(|value| remote.predicted_conflicts(&branch, value));
    let _publication = hold_publication(&store)?;
    let fetched = match &downloaded {
        Some(downloaded) => publish(&store, downloaded)?,
        None => 0,
    } + records::receive(&store, &listed, &arrived)?;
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
    let mut body = object(json!({
        "branch": branch,
        "local": local,
        "remote": hosted,
        "relation": relation.as_str(),
        "fetched": fetched,
    }));
    if let Some(predicted) = predicted {
        body.insert("predictedConflicts".to_string(), predicted);
    }
    Ok((if fetched > 0 { "pulled" } else { "up-to-date" }, body))
}
