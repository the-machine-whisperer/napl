use crate::auth::{token_hash, Role};
use crate::cas::{current_ref, write_move, CasContext, CasRequest};
use crate::collect::remove_unindexed;
use crate::db::{db_err, scoped, set, Db};
use crate::hold::{self, Access};
use crate::locks::{self, Space};
use crate::s3::{ObjectStore, Stored};
use crate::wire::{unavailable, SyncError};
use napl::amend::outline;
use napl_store::store_blocks::{segment, SEG_VERSION};
use napl_store::store_hash::{
    canonical_json, envelope_bytes, object_name, verify_object, ObjectKind,
};
use napl_store::store_merge::{
    conflict_json, merge_modules, relate, ModuleInput, Modules, Relation,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::ops::DerefMut;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_postgres::Transaction;

pub const WORKER: &str = "merge-worker";
const TARGETS: [&str; 2] = ["branches/main", "branches/master"];
const SENTENCE_HASH_DIGITS: usize = 16;
/// How often a server looks for the previews that are owed, besides what its
/// own pushes name.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// A preview that failed is tried again after no look, then 1, 3, 7, 15 and from
/// then on 31, which is about a minute.
const LONGEST_DOUBLING: u32 = 5;
/// How long the database lets a claim say nothing, so that a server whose host is
/// gone does not keep it.
const CLAIM_SILENCE: Duration = Duration::from_secs(10);
/// How often the maker of a preview says something on its claim.
const CLAIM_BEAT: Duration = Duration::from_secs(2);
/// How long one preview may take. One server makes them one after another, so
/// this is how long one project can keep the others waiting.
const PREVIEW_TIME: Duration = Duration::from_secs(30);
/// Which projects are owed a preview. It is read past row-level security,
/// through a policy that lets one read this table and nothing else.
pub const OWED_SQL: &str = "select org, project from owed_previews";

/// Writes that the preview of a project is owed up to a version of its refs. The
/// transaction that moves a ref does this, so no answer to a move goes out
/// without it.
pub async fn owe(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    version: i64,
) -> Result<(), SyncError> {
    tx.execute(
        "insert into owed_previews (org, project, version) values ($1, $2, $3) \
         on conflict (project) do update set version = excluded.version",
        &[&org, &project, &version],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Job {
    org: String,
    project: String,
}

/// How often the preview of a project failed here, and how many looks pass
/// before the next try.
#[derive(Default)]
struct Failed {
    times: u32,
    wait: u32,
}

impl Failed {
    fn once_more(&mut self) {
        self.wait = (1 << self.times.min(LONGEST_DOUBLING)) - 1;
        self.times = self.times.saturating_add(1);
    }
}

enum Made {
    /// Nothing is left to do here: the preview is made, nothing was owed, or
    /// another server holds the claim.
    Done,
    /// A later move came while it was made.
    Again,
}

#[derive(Clone)]
pub struct MergeQueue {
    jobs: mpsc::UnboundedSender<Job>,
}

impl MergeQueue {
    pub fn start(db: Db, store: ObjectStore) -> MergeQueue {
        let (jobs, incoming) = mpsc::unbounded_channel();
        tokio::spawn(work(db, store, incoming));
        MergeQueue { jobs }
    }

    /// Makes the preview of a project now rather than at the next look. What is
    /// owed is in the database, so this only says where to look.
    pub fn enqueue(&self, org: &str, project: &str) {
        let _ = self.jobs.send(Job {
            org: org.to_string(),
            project: project.to_string(),
        });
    }
}

/// Makes the previews that are owed, one at a time: what a push here names at
/// once, and what the table holds at every look, the first of them at the start.
async fn work(db: Db, store: ObjectStore, mut incoming: mpsc::UnboundedReceiver<Job>) {
    let mut looks = tokio::time::interval(LOOK_EVERY);
    looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failed: BTreeMap<Job, Failed> = BTreeMap::new();
    let mut due: BTreeSet<Job> = BTreeSet::new();
    let mut abandoned: BTreeMap<String, Arc<()>> = BTreeMap::new();
    loop {
        tokio::select! {
            job = incoming.recv() => match job {
                Some(job) => {
                    failed.remove(&job);
                    due.insert(job);
                }
                None => return,
            },
            _ = looks.tick() => look(&db, &mut failed, &mut due).await,
            () = std::future::ready(()), if !due.is_empty() => {}
        }
        while let Ok(job) = incoming.try_recv() {
            failed.remove(&job);
            due.insert(job);
        }
        for job in std::mem::take(&mut due) {
            abandoned.retain(|_, running| Arc::strong_count(running) > 1);
            if abandoned.contains_key(&job.org) {
                continue;
            }
            let running = Arc::new(());
            let worker = Worker {
                db: &db,
                store: &store,
                job: &job,
                running: &running,
            };
            let made = worker.claimed().await;
            if Arc::strong_count(&running) > 1 {
                abandoned.insert(job.org.clone(), running);
            }
            match made {
                Ok(Made::Done) => {
                    failed.remove(&job);
                }
                Ok(Made::Again) => {
                    failed.remove(&job);
                    due.insert(job);
                }
                Err(error) if matches!(error.outcome, "frozen" | "suspended") => {}
                Err(error) => {
                    eprintln!("merge preview of a project failed: {}", error.outcome);
                    failed.entry(job).or_default().once_more();
                }
            }
        }
    }
}

/// Adds every project that is owed a preview, but not one that failed a moment
/// ago, and forgets the failures of those that are owed nothing any more.
async fn look(db: &Db, failed: &mut BTreeMap<Job, Failed>, due: &mut BTreeSet<Job>) {
    match owed(db).await {
        Ok(owed) => {
            failed.retain(|job, _| owed.contains(job));
            for job in owed {
                match failed.get_mut(&job) {
                    Some(failed) if failed.wait > 0 => failed.wait -= 1,
                    _ => {
                        due.insert(job);
                    }
                }
            }
        }
        Err(error) => eprintln!("the look for owed merge previews failed: {}", error.outcome),
    }
}

async fn owed(db: &Db) -> Result<BTreeSet<Job>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    set(&tx, "app.previews", "look").await?;
    let rows = tx.query(OWED_SQL, &[]).await.map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(rows
        .iter()
        .map(|row| Job {
            org: row.get(0),
            project: row.get(1),
        })
        .collect())
}

/// Does the work and says something on the claim meanwhile, so that the database
/// keeps it.
async fn beating<T>(claim: &Transaction<'_>, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    let mut beats = tokio::time::interval(CLAIM_BEAT);
    loop {
        tokio::select! {
            done = &mut work => return done,
            _ = beats.tick() => {
                let _ = claim.simple_query("").await;
            }
        }
    }
}

/// An error when the database has ended the claim.
async fn still_claimed(claim: &Transaction<'_>) -> Result<(), SyncError> {
    claim.simple_query("").await.map_err(db_err)?;
    Ok(())
}

async fn silence_limit(tx: &Transaction<'_>) -> Result<(), SyncError> {
    let limit = CLAIM_SILENCE.as_millis().to_string();
    set(tx, "idle_in_transaction_session_timeout", &limit).await
}

struct Worker<'a> {
    db: &'a Db,
    store: &'a ObjectStore,
    job: &'a Job,
    /// Held by whatever of this preview runs away from the runtime, which a
    /// preview that is given up cannot stop.
    running: &'a Arc<()>,
}

#[derive(Default)]
struct Graph {
    event_of_snapshot: HashMap<String, String>,
    snapshot_of_event: BTreeMap<String, String>,
    parents: HashMap<String, Vec<String>>,
}

fn unreadable(detail: impl std::fmt::Display) -> SyncError {
    unavailable(format!("stored object: {detail}"))
}

impl Worker<'_> {
    /// Runs what may keep a processor long away from the runtime, so that the
    /// claim goes on being spoken for meanwhile, the preview's time can end, and
    /// a panic there fails one preview only.
    async fn apart<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, SyncError> {
        let running = self.running.clone();
        tokio::task::spawn_blocking(move || {
            let _running = running;
            work()
        })
        .await
        .map_err(|error| unavailable(format!("merge preview: {error}")))
    }

    async fn graph(&self) -> Result<Graph, SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        let rows = tx
            .query(
                "select src, dst, role from edges where project = $1 and role in ('event', 'event-parent')",
                &[&self.job.project],
            )
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        let mut graph = Graph::default();
        for row in &rows {
            let (src, dst, role): (String, String, String) = (row.get(0), row.get(1), row.get(2));
            if role == "event" {
                graph.event_of_snapshot.insert(src.clone(), dst.clone());
                graph.snapshot_of_event.insert(dst, src);
            } else {
                graph.parents.entry(src).or_default().push(dst);
            }
        }
        Ok(graph)
    }

    /// Takes the project's claim, which one server at a time holds for the
    /// length of a transaction, and does not wait for it.
    async fn take(&self, claim: &Transaction<'_>) -> Result<bool, SyncError> {
        silence_limit(claim).await?;
        let key = locks::number(&format!("preview {}", self.job.project));
        let row = claim
            .query_one(
                "select pg_try_advisory_xact_lock($1, $2)",
                &[&(Space::Service as i32), &key],
            )
            .await
            .map_err(db_err)?;
        Ok(row.get(0))
    }

    /// Makes the preview under the claim and takes the row away with the claim,
    /// unless a later move has come to it meanwhile. Who does not get the claim
    /// leaves the project to who has it: the row stays for whatever that one
    /// does not cover. A preview that takes longer than its time is given up
    /// and its row goes too, so only the next push owes another.
    async fn claimed(&self) -> Result<Made, SyncError> {
        let mut conn = self.db.conn().await?;
        let claim = scoped(&mut conn, &self.job.org).await?;
        if !self.take(&claim).await? {
            return Ok(Made::Done);
        }
        let Some((version, refs)) = self.owed_refs().await? else {
            return Ok(Made::Done);
        };
        let preview = tokio::time::timeout(PREVIEW_TIME, self.preview(&claim, &refs));
        match beating(&claim, preview).await {
            Ok(made) => made?,
            Err(_) => eprintln!(
                "a merge preview took longer than {} seconds and is given up",
                PREVIEW_TIME.as_secs()
            ),
        }
        let settled = claim
            .execute(
                "delete from owed_previews where project = $1 and version = $2",
                &[&self.job.project, &version],
            )
            .await
            .map_err(db_err)?;
        claim.commit().await.map_err(db_err)?;
        Ok(match settled {
            0 => Made::Again,
            _ => Made::Done,
        })
    }

    /// The version a preview is owed for and the refs, read in one statement so
    /// that the version covers them, or nothing when none is owed.
    async fn owed_refs(&self) -> Result<Option<(i64, BTreeMap<String, String>)>, SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        let rows = tx
            .query(
                "select o.version, r.name, r.value from owed_previews o \
                 left join refs r on r.project = o.project and r.value is not null \
                 where o.project = $1",
                &[&self.job.project],
            )
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        let Some(version) = rows.first().map(|row| row.get(0)) else {
            return Ok(None);
        };
        let refs = rows
            .iter()
            .filter_map(|row| Some((row.get::<_, Option<String>>(1)?, row.get(2))))
            .collect();
        Ok(Some((version, refs)))
    }

    async fn payload(&self, name: &str) -> Result<(ObjectKind, Vec<u8>), SyncError> {
        let bytes = self
            .store
            .get(&self.job.project, name)
            .await?
            .ok_or_else(|| unreadable(format!("{name} is missing")))?;
        let verified = verify_object(name, &bytes).map_err(unreadable)?;
        Ok((verified.kind, verified.payload))
    }

    async fn object(&self, name: &str) -> Result<Value, SyncError> {
        let (_, payload) = self.payload(name).await?;
        serde_json::from_slice(&payload).map_err(unreadable)
    }

    async fn text(&self, name: &str) -> Result<String, SyncError> {
        let (_, payload) = self.payload(name).await?;
        Ok(String::from_utf8_lossy(&payload).into_owned())
    }

    async fn modules(&self, snapshot: &str) -> Result<Option<Modules>, SyncError> {
        let value = self.object(snapshot).await?;
        let Some(states) = value.get("states").and_then(Value::as_array) else {
            return Ok(None);
        };
        let mut out = Modules::new();
        for entry in states {
            let (Some(target), Some(module), Some(state)) = (
                entry.get("target").and_then(Value::as_str),
                entry.get("module").and_then(Value::as_str),
                entry.get("state").and_then(Value::as_str),
            ) else {
                return Ok(None);
            };
            let mut state = self.object(state).await?;
            let prompt = state
                .as_object_mut()
                .and_then(|body| body.remove("prompt"))
                .and_then(|prompt| prompt.as_str().map(str::to_string));
            let source = match prompt {
                Some(prompt) => self.text(&prompt).await?,
                None => String::new(),
            };
            let generated = BTreeMap::from([(
                "state".to_string(),
                String::from_utf8_lossy(&canonical_json(&state)).into_owned(),
            )]);
            out.insert(
                format!("{target}:{module}"),
                ModuleInput {
                    source,
                    generated: Some(generated),
                },
            );
        }
        Ok(Some(out))
    }

    async fn branch_conflicts(
        &self,
        graph: &Graph,
        target: &str,
        source: &str,
    ) -> Result<Vec<Value>, SyncError> {
        let (Some(ours), Some(theirs)) = (
            graph.event_of_snapshot.get(target),
            graph.event_of_snapshot.get(source),
        ) else {
            return Ok(Vec::new());
        };
        let mut parents = |event: &str| graph.parents.get(event).cloned().unwrap_or_default();
        let bases = match relate(ours, theirs, &mut parents) {
            Relation::Diverged { bases } => bases,
            _ => return Ok(Vec::new()),
        };
        let [base] = bases.as_slice() else {
            let detail = if bases.is_empty() {
                "no common ancestor"
            } else {
                "more than one merge base"
            };
            return Ok(vec![json!({"level": "history", "detail": detail})]);
        };
        let Some(base) = graph.snapshot_of_event.get(base) else {
            return Ok(vec![
                json!({"level": "history", "detail": "the merge base has no stored snapshot"}),
            ]);
        };
        let (Some(base), Some(ours), Some(theirs)) = (
            self.modules(base).await?,
            self.modules(target).await?,
            self.modules(source).await?,
        ) else {
            return Ok(Vec::new());
        };
        self.apart(move || {
            merge_modules(&base, &ours, &theirs)
                .conflicts()
                .iter()
                .map(conflict_json)
                .collect()
        })
        .await
    }

    async fn proposal_conflicts(
        &self,
        target: &str,
        proposal: &str,
    ) -> Result<Vec<Value>, SyncError> {
        let proposal = self.object(proposal).await?;
        let (Some(base), Some(module), Some(ops)) = (
            proposal.get("base").and_then(Value::as_str),
            proposal.get("module").and_then(Value::as_str),
            proposal.get("ops").and_then(Value::as_array),
        ) else {
            return Ok(Vec::new());
        };
        let (Some(base), Some(head)) = (self.modules(base).await?, self.modules(target).await?)
        else {
            return Ok(Vec::new());
        };
        let source = |modules: &Modules| {
            modules
                .iter()
                .find(|(key, _)| key.split_once(':').is_some_and(|(_, name)| name == module))
                .map(|(_, input)| input.source.clone())
        };
        let Some(before) = source(&base) else {
            return Ok(Vec::new());
        };
        let Some(after) = source(&head) else {
            return Ok(vec![json!({"level": "module", "module": module})]);
        };
        let (module, ops) = (module.to_string(), ops.clone());
        self.apart(move || op_conflicts(&module, &before, &after, &ops))
            .await
    }

    async fn writable(&self) -> Result<(), SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        hold::require(&tx, &self.job.project, Access::Write).await?;
        tx.commit().await.map_err(db_err)
    }

    /// Writes what the project's conflicts are now, as its refs show them.
    async fn preview(
        &self,
        claim: &Transaction<'_>,
        refs: &BTreeMap<String, String>,
    ) -> Result<(), SyncError> {
        self.writable().await?;
        let graph = self.graph().await?;
        let target = TARGETS.iter().find_map(|name| refs.get_key_value(*name));
        let mut wanted: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        if let Some((target_name, target_value)) = target {
            for (name, value) in refs {
                let conflicts = if name.starts_with("branches/") && name != target_name {
                    self.branch_conflicts(&graph, target_value, value).await?
                } else if name.starts_with("proposals/") {
                    self.proposal_conflicts(target_value, value).await?
                } else {
                    continue;
                };
                if !conflicts.is_empty() {
                    let report = json!({
                        "v": 1,
                        "source": name,
                        "sourceValue": value,
                        "target": target_name,
                        "targetValue": target_value,
                        "conflicts": conflicts,
                    });
                    wanted.insert(conflict_ref(name), canonical_json(&report));
                }
            }
        }
        for (name, report) in &wanted {
            let hash = object_name(ObjectKind::Blob, report);
            if refs.get(name) != Some(&hash) {
                self.publish_blob(&hash, report).await?;
                still_claimed(claim).await?;
                let next = Some(hash.as_str());
                locks::insist(|| self.move_ref(name, next)).await?;
            }
        }
        for name in refs
            .keys()
            .filter(|name| name.starts_with("conflicts/") && !wanted.contains_key(*name))
        {
            still_claimed(claim).await?;
            locks::insist(|| self.move_ref(name, None)).await?;
        }
        Ok(())
    }

    /// Puts the bytes of a report and then the row that counts them, as an
    /// upload does, and holds nothing of the project meanwhile. Bytes it put
    /// that end with no row are removed.
    async fn publish_blob(&self, hash: &str, report: &[u8]) -> Result<(), SyncError> {
        let bytes = envelope_bytes(ObjectKind::Blob, report);
        let project = &self.job.project;
        let stored = self
            .store
            .put_if_absent(project, hash, bytes.clone())
            .await?;
        let mut made = stored == Stored::Created;
        let indexed = self.index_blob(hash, bytes, &mut made).await;
        if indexed.is_err() && made {
            if let Err(left) = self.discard(hash).await {
                eprintln!(
                    "bytes without a row stay in the bucket until gc: {}",
                    left.outcome
                );
            }
        }
        indexed
    }

    async fn discard(&self, hash: &str) -> Result<bool, SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        silence_limit(&tx).await?;
        remove_unindexed(tx, self.store, &self.job.org, &self.job.project, hash).await
    }

    /// Waits for the project's byte count as an upload does. Bytes that were
    /// there already are put again, since whoever put them may have just removed
    /// them; the new row keeps others from removing them after that. The project's
    /// row comes last, only to read the switches and commit, so a freeze that is
    /// committed is always seen.
    async fn index_blob(
        &self,
        hash: &str,
        bytes: Vec<u8>,
        made: &mut bool,
    ) -> Result<(), SyncError> {
        let size = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        silence_limit(&tx).await?;
        let created = tx
            .execute(
                "insert into objects (org, project, hash, kind, size, uploaded_by) values ($1, $2, $3, 'blob', $4, $5) \
                 on conflict do nothing",
                &[&self.job.org, &self.job.project, &hash, &size, &WORKER],
            )
            .await
            .map_err(db_err)?
            == 1;
        if created && !*made {
            let again = self
                .store
                .put_if_absent(&self.job.project, hash, bytes)
                .await?;
            *made = again == Stored::Created;
        }
        locks::project_briefly(&tx, &self.job.project).await?;
        hold::require(&tx, &self.job.project, Access::Write).await?;
        tx.commit().await.map_err(db_err)
    }

    async fn keep(&self, tx: &Transaction<'_>, report: &str) -> Result<(), SyncError> {
        let kept = tx
            .execute(
                "update objects set unreachable_since = null where project = $1 and hash = $2",
                &[&self.job.project, &report],
            )
            .await
            .map_err(db_err)?;
        match kept {
            1 => Ok(()),
            _ => Err(unavailable("the report was collected before its ref moved")),
        }
    }

    /// Takes the project's row for the ref alone, so an operator's switch waits
    /// for the move or is seen by it, and so does a `gc` that would take the
    /// report away.
    async fn move_ref(&self, name: &str, next: Option<&str>) -> Result<(), SyncError> {
        let next = next.map(str::to_string);
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        locks::project_briefly(&tx, &self.job.project).await?;
        hold::require(&tx, &self.job.project, Access::Write).await?;
        if let Some(report) = &next {
            self.keep(&tx, report).await?;
        }
        let current = current_ref(&tx, &self.job.project, name).await?;
        if current.value == next {
            return Ok(());
        }
        let ctx = CasContext {
            project: self.job.project.clone(),
            org: self.job.org.clone(),
            actor: WORKER.to_string(),
            role: Role::Owner,
            request_id: format!("merge-{}", &token_hash(&format!("{name}{next:?}"))[..16]),
        };
        let request = CasRequest {
            expected: current.value,
            next,
            closure: Vec::new(),
            promised: Vec::new(),
            decisions: Vec::new(),
            reason: None,
            reset: false,
            records: None,
        };
        write_move(&tx, &ctx, name, &request, None).await?;
        tx.commit().await.map_err(db_err)
    }
}

pub fn conflict_ref(source: &str) -> String {
    format!("conflicts/{}", &token_hash(source)[..32])
}

fn sentence_hashes(source: &str) -> BTreeSet<String> {
    segment(source, SEG_VERSION)
        .sub_spans
        .iter()
        .map(|span| {
            span.content_hash
                .chars()
                .take(SENTENCE_HASH_DIGITS)
                .collect()
        })
        .collect()
}

/// The anchors of a prompt as `napl` reads them, the one of the text before the
/// first heading among them.
pub fn anchors(source: &str) -> BTreeSet<String> {
    outline(source)
        .sections
        .into_iter()
        .map(|section| section.anchor)
        .collect()
}

fn op_conflicts(module: &str, before: &str, after: &str, ops: &[Value]) -> Vec<Value> {
    if before == after {
        return Vec::new();
    }
    let (old_sentences, new_sentences) = (sentence_hashes(before), sentence_hashes(after));
    let (old_anchors, new_anchors) = match ops.iter().any(|op| op.get("section").is_some()) {
        true => (anchors(before), anchors(after)),
        false => (BTreeSet::new(), BTreeSet::new()),
    };
    let mut out = Vec::new();
    for op in ops {
        for key in ["sentence", "after"] {
            let Some(hash) = op
                .get(key)
                .and_then(Value::as_str)
                .and_then(|id| id.split_once(':'))
            else {
                continue;
            };
            if old_sentences.contains(hash.1) && !new_sentences.contains(hash.1) {
                out.push(json!({"level": "sentence", "module": module, "sentence": op[key]}));
            }
        }
        let Some(section) = op.get("section").and_then(Value::as_str) else {
            continue;
        };
        if old_anchors.contains(section) && !new_anchors.contains(section) {
            out.push(json!({"level": "section", "module": module, "section": section}));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposal_conflicts_only_when_what_it_edits_moved() {
        let before = "---\nmodule: m\n---\n## Greeting\nSay hello. Wave.\n";
        let after = "---\nmodule: m\n---\n## Greeting\nSay goodbye. Wave.\n";
        let id = segment(before, SEG_VERSION)
            .sub_spans
            .iter()
            .find(|span| before[span.byte_start as usize..span.byte_end as usize].contains("hello"))
            .map(|span| {
                format!(
                    "{}.{}:{}",
                    span.parent_atom_index,
                    span.sub_index,
                    &span.content_hash[..16]
                )
            })
            .expect("a sentence");
        let ops = vec![json!({"op": "modify-sentence", "sentence": id, "text": "Hi."})];
        assert_eq!(op_conflicts("m", before, after, &ops).len(), 1);
        assert!(op_conflicts("m", before, before, &ops).is_empty());
        let untouched = vec![json!({"op": "add-sentence", "section": "greeting", "text": "Bow."})];
        assert!(op_conflicts("m", before, after, &untouched).is_empty());
    }
}
