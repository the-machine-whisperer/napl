use crate::auth::{token_hash, Role};
use crate::cas::{current_ref, write_move, CasContext, CasRequest};
use crate::collect::remove_unindexed;
use crate::db::{db_err, scoped, Db};
use crate::hold::{self, Access};
use crate::locks;
use crate::s3::{ObjectStore, Stored};
use crate::wire::{unavailable, SyncError};
use napl_store::store_blocks::{segment, SEG_VERSION};
use napl_store::store_hash::{
    canonical_json, envelope_bytes, object_name, verify_object, ObjectKind,
};
use napl_store::store_merge::{
    conflict_json, merge_modules, relate, ModuleInput, Modules, Relation,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_postgres::Transaction;

pub const WORKER: &str = "merge-worker";
const TARGETS: [&str; 2] = ["branches/main", "branches/master"];
const SENTENCE_HASH_DIGITS: usize = 16;
const HELD_RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Job {
    org: String,
    project: String,
}

#[derive(Clone)]
pub struct MergeQueue {
    jobs: mpsc::UnboundedSender<Job>,
}

impl MergeQueue {
    pub fn start(db: Db, store: ObjectStore) -> MergeQueue {
        let (jobs, mut incoming) = mpsc::unbounded_channel::<Job>();
        tokio::spawn(async move {
            let mut held: BTreeSet<Job> = BTreeSet::new();
            loop {
                let first = tokio::select! {
                    job = incoming.recv() => match job {
                        Some(job) => Some(job),
                        None => return,
                    },
                    () = tokio::time::sleep(HELD_RETRY), if !held.is_empty() => None,
                };
                let waited = std::mem::take(&mut held);
                let mut batch = waited.clone();
                batch.extend(first);
                while let Ok(more) = incoming.try_recv() {
                    batch.insert(more);
                }
                for job in batch {
                    let worker = Worker {
                        db: &db,
                        store: &store,
                        job: &job,
                    };
                    match worker.preview().await {
                        Ok(()) => {}
                        Err(error)
                            if matches!(error.outcome, "frozen" | "suspended")
                                || (waited.contains(&job) && worker.writable().await.is_err()) =>
                        {
                            held.insert(job);
                        }
                        Err(error) => {
                            eprintln!("merge preview of a project failed: {}", error.outcome)
                        }
                    }
                }
            }
        });
        MergeQueue { jobs }
    }

    pub fn enqueue(&self, org: &str, project: &str) {
        let _ = self.jobs.send(Job {
            org: org.to_string(),
            project: project.to_string(),
        });
    }
}

struct Worker<'a> {
    db: &'a Db,
    store: &'a ObjectStore,
    job: &'a Job,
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

    async fn refs(&self) -> Result<BTreeMap<String, String>, SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        let rows = tx
            .query(
                "select name, value from refs where project = $1 and value is not null",
                &[&self.job.project],
            )
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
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
        Ok(merge_modules(&base, &ours, &theirs)
            .conflicts()
            .iter()
            .map(conflict_json)
            .collect())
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
        Ok(op_conflicts(module, &before, &after, ops))
    }

    async fn writable(&self) -> Result<(), SyncError> {
        let mut conn = self.db.conn().await?;
        let tx = scoped(&mut conn, &self.job.org).await?;
        hold::require(&tx, &self.job.project, Access::Write).await?;
        tx.commit().await.map_err(db_err)
    }

    async fn preview(&self) -> Result<(), SyncError> {
        self.writable().await?;
        let refs = self.refs().await?;
        let graph = self.graph().await?;
        let target = TARGETS.iter().find_map(|name| refs.get_key_value(*name));
        let mut wanted: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        if let Some((target_name, target_value)) = target {
            for (name, value) in &refs {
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
                let next = Some(hash.as_str());
                locks::insist(|| self.move_ref(name, next)).await?;
            }
        }
        for name in refs
            .keys()
            .filter(|name| name.starts_with("conflicts/") && !wanted.contains_key(*name))
        {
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

fn anchors(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            let text = line.trim_start_matches('#').trim();
            match text
                .rfind("{#")
                .and_then(|open| text[open + 2..].strip_suffix('}'))
            {
                Some(anchor) => anchor.trim().to_string(),
                None => slug(text),
            }
        })
        .collect()
}

fn slug(title: &str) -> String {
    let mut out = String::new();
    for character in title.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
            out.push(character);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn op_conflicts(module: &str, before: &str, after: &str, ops: &[Value]) -> Vec<Value> {
    if before == after {
        return Vec::new();
    }
    let (old_sentences, new_sentences) = (sentence_hashes(before), sentence_hashes(after));
    let (old_anchors, new_anchors) = (anchors(before), anchors(after));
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
        let leaf = section.rsplit('.').next().unwrap_or(section);
        if old_anchors.contains(leaf) && !new_anchors.contains(leaf) {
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
