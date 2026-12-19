#![cfg(feature = "proto")]

use crate::db::{db_err, Db};
use crate::refname::RefKind;
use crate::wire::{
    cas_conflict, closure_missing, decision_invalid, draft_not_syncable, kind_mismatch, promised_invalid,
    promised_uploaded, usage, SyncError,
};
use tokio_postgres::Transaction;
use std::collections::{HashMap, HashSet};

const WALK_SQL: &str = "
with recursive walk (hash) as (
    select $2::text
    union
    select e.dst from walk w
    join edges e on e.project = $1 and e.src = w.hash and not e.promisable
    where not exists (select 1 from closed c where c.project = $1 and c.hash = w.hash)
)
select w.hash, o.kind from walk w
left join objects o on o.project = $1 and o.hash = w.hash";

const DESCENDS_SQL: &str = "
with recursive anc (hash) as (
    select $2::text
    union
    select e.dst from anc a
    join edges e on e.project = $1 and e.src = a.hash and e.role = 'parent'
)
select exists (select 1 from anc where hash = $3 and hash <> $2)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasRequest {
    pub expected: Option<String>,
    pub next: Option<String>,
    pub closure: Vec<String>,
    pub promised: Vec<String>,
    pub decisions: Vec<String>,
    pub reason: Option<String>,
    pub reset: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasContext {
    pub project: String,
    pub org: String,
    pub actor: String,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasOk {
    pub value: Option<String>,
    pub version: i64,
}

fn dedupe(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    names.into_iter().filter(|name| seen.insert(name.clone())).collect()
}

async fn kinds_of(
    tx: &Transaction<'_>,
    project: &str,
    names: &[String],
) -> Result<HashMap<String, String>, SyncError> {
    let rows = tx
        .query(
            "select hash, kind from objects where project = $1 and hash = any($2)",
            &[&project, &names],
        )
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

struct Walk {
    nodes: Vec<(String, Option<String>)>,
}

impl Walk {
    fn absent(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|(_, kind)| kind.is_none())
            .map(|(hash, _)| hash.clone())
            .collect()
    }

    fn kind_of(&self, hash: &str) -> Option<&str> {
        self.nodes
            .iter()
            .find(|(node, _)| node == hash)
            .and_then(|(_, kind)| kind.as_deref())
    }

    fn contains(&self, hash: &str) -> bool {
        self.nodes.iter().any(|(node, _)| node == hash)
    }

    fn of_kind(&self, wanted: &str) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|(_, kind)| kind.as_deref() == Some(wanted))
            .map(|(hash, _)| hash.clone())
            .collect()
    }
}

async fn walk_from(tx: &Transaction<'_>, project: &str, next: &str) -> Result<Walk, SyncError> {
    let rows = tx.query(WALK_SQL, &[&project, &next]).await.map_err(db_err)?;
    Ok(Walk {
        nodes: rows.iter().map(|row| (row.get(0), row.get(1))).collect(),
    })
}

async fn check_presence(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    request: &CasRequest,
) -> Result<Option<Walk>, SyncError> {
    let wanted = dedupe(request.closure.iter().chain(&request.decisions).cloned());
    let kinds = kinds_of(tx, &ctx.project, &wanted).await?;
    let mut missing: Vec<String> = wanted.iter().filter(|name| !kinds.contains_key(*name)).cloned().collect();
    let walk = match &request.next {
        Some(next) => Some(walk_from(tx, &ctx.project, next).await?),
        None => None,
    };
    if let Some(walk) = &walk {
        missing.extend(walk.absent());
    }
    let missing = dedupe(missing);
    if !missing.is_empty() {
        return Err(closure_missing(&missing));
    }
    for decision in &request.decisions {
        if kinds.get(decision).map(String::as_str) != Some("decision") {
            return Err(decision_invalid(format!("{decision} is not a decision object")));
        }
    }
    Ok(walk)
}

async fn check_promised(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    request: &CasRequest,
    walk: Option<&Walk>,
) -> Result<(), SyncError> {
    let promised = dedupe(request.promised.iter().cloned());
    if promised.is_empty() {
        return Ok(());
    }
    if let Some(next) = request.next.as_ref().filter(|next| promised.contains(next)) {
        return Err(promised_invalid(std::slice::from_ref(next)));
    }
    let reached: Vec<String> = promised
        .iter()
        .filter(|hash| walk.is_some_and(|walk| walk.contains(hash)))
        .cloned()
        .collect();
    if !reached.is_empty() {
        return Err(promised_invalid(&reached));
    }
    let stored: Vec<String> = kinds_of(tx, &ctx.project, &promised).await?.into_keys().collect();
    if stored.is_empty() {
        Ok(())
    } else {
        Err(promised_uploaded(&sorted(stored)))
    }
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

fn check_kind(kind: RefKind, next: &str, walk: &Walk) -> Result<(), SyncError> {
    let (wanted, label) = match kind {
        RefKind::Branch => ("snapshot", "a branch"),
        _ => ("proposal", "a proposal ref"),
    };
    match walk.kind_of(next) {
        Some(found) if found == wanted => Ok(()),
        Some(found) => Err(kind_mismatch(format!("{label} points at a {wanted}, not a {found}"))),
        None => Err(kind_mismatch(format!("{label} points at a {wanted}"))),
    }
}

async fn check_drafts(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    kind: RefKind,
    request: &CasRequest,
    walk: &Walk,
) -> Result<(), SyncError> {
    let proposals = walk.of_kind("proposal");
    let mut unapproved: Vec<String> = Vec::new();
    if !proposals.is_empty() {
        let rows = tx
            .query(
                "select subject_id from decisions where project = $1 and subject_kind = 'proposal' \
                 and outcome = 'approved' and subject_id = any($2)",
                &[&ctx.project, &proposals],
            )
            .await
            .map_err(db_err)?;
        let approved: HashSet<String> = rows.iter().map(|row| row.get(0)).collect();
        unapproved.extend(proposals.into_iter().filter(|hash| !approved.contains(hash)));
    }
    if let (RefKind::Proposal, Some(next)) = (kind, &request.next) {
        if !named_by_decisions(tx, ctx, next, &request.decisions).await? && !unapproved.contains(next) {
            unapproved.push(next.clone());
        }
    }
    if unapproved.is_empty() {
        Ok(())
    } else {
        Err(draft_not_syncable(&unapproved))
    }
}

async fn named_by_decisions(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    next: &str,
    decisions: &[String],
) -> Result<bool, SyncError> {
    if decisions.is_empty() {
        return Ok(false);
    }
    let row = tx
        .query_opt(
            "select 1 from decisions where project = $1 and hash = any($2) and subject_kind = 'proposal' \
             and outcome = 'approved' and subject_id = $3 limit 1",
            &[&ctx.project, &decisions, &next],
        )
        .await
        .map_err(db_err)?;
    Ok(row.is_some())
}

async fn descends(tx: &Transaction<'_>, project: &str, next: &str, expected: &str) -> Result<bool, SyncError> {
    let row = tx
        .query_one(DESCENDS_SQL, &[&project, &next, &expected])
        .await
        .map_err(db_err)?;
    Ok(row.get(0))
}

async fn check_fast_forward(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    request: &CasRequest,
    current: &crate::db::RefState,
) -> Result<(), SyncError> {
    let non_ff = || cas_conflict(current.value.as_deref(), current.version, "non-fast-forward");
    match (&request.expected, &request.next) {
        (None, Some(_)) => Ok(()),
        (Some(expected), Some(next)) => {
            if descends(tx, &ctx.project, next, expected).await? {
                Ok(())
            } else {
                Err(non_ff())
            }
        }
        _ => Err(non_ff()),
    }
}

async fn write_move(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    ref_name: &str,
    request: &CasRequest,
    walk: Option<&Walk>,
) -> Result<CasOk, SyncError> {
    let project = &ctx.project;
    let version: i64 = tx
        .query_one(
            "update projects set version = version + 1 where id = $1 returning version",
            &[project],
        )
        .await
        .map_err(db_err)?
        .get(0);
    tx.execute(
        "insert into refs (project, name, value, version, updated_by, updated_at) values ($1, $2, $3, $4, $5, now()) \
         on conflict (project, name) do update set value = excluded.value, version = excluded.version, \
         updated_by = excluded.updated_by, updated_at = excluded.updated_at",
        &[project, &ref_name, &request.next, &version, &ctx.actor],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "insert into events (project, version, ref, before, after, reset, request_id) values ($1, $2, $3, $4, $5, $6, $7)",
        &[
            project,
            &version,
            &ref_name,
            &request.expected,
            &request.next,
            &request.reset,
            &ctx.request_id,
        ],
    )
    .await
    .map_err(db_err)?;
    let action = if request.reset { "ref.reset" } else { "ref.cas" };
    tx.execute(
        "insert into audit (org, project, actor, action, target, before, after, request_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
        &[
            &ctx.org,
            project,
            &ctx.actor,
            &action,
            &ref_name,
            &request.expected,
            &request.next,
            &ctx.request_id,
        ],
    )
    .await
    .map_err(db_err)?;
    if !request.decisions.is_empty() {
        tx.execute(
            "insert into move_decisions (project, version, decision) select $1, $2, unnest($3::text[]) \
             on conflict do nothing",
            &[project, &version, &request.decisions],
        )
        .await
        .map_err(db_err)?;
    }
    if let Some(walk) = walk {
        let nodes: Vec<String> = walk.nodes.iter().map(|(hash, _)| hash.clone()).collect();
        tx.execute(
            "insert into closed (project, hash) select $1, unnest($2::text[]) on conflict do nothing",
            &[project, &nodes],
        )
        .await
        .map_err(db_err)?;
    }
    Ok(CasOk {
        value: request.next.clone(),
        version,
    })
}

pub async fn cas(
    db: &Db,
    ctx: &CasContext,
    ref_name: &str,
    kind: RefKind,
    request: &CasRequest,
) -> Result<CasOk, SyncError> {
    if request.expected.is_none() && request.next.is_none() {
        return Err(usage("a CAS that moves nothing: expected and next are both null"));
    }
    let mut conn = db.conn().await?;
    let tx = conn.transaction().await.map_err(db_err)?;
    tx.query_one("select version from projects where id = $1 for update", &[&ctx.project])
        .await
        .map_err(db_err)?;
    let walk = check_presence(&tx, ctx, request).await?;
    check_promised(&tx, ctx, request, walk.as_ref()).await?;
    if let (Some(next), Some(walk)) = (&request.next, &walk) {
        check_kind(kind, next, walk)?;
        check_drafts(&tx, ctx, kind, request, walk).await?;
    }
    let row = tx
        .query_opt(
            "select value, version from refs where project = $1 and name = $2",
            &[&ctx.project, &ref_name],
        )
        .await
        .map_err(db_err)?;
    let current = match row {
        Some(row) => crate::db::RefState {
            value: row.get(0),
            version: row.get(1),
        },
        None => crate::db::RefState {
            value: None,
            version: 0,
        },
    };
    if current.value != request.expected {
        return Err(cas_conflict(current.value.as_deref(), current.version, "stale-expected"));
    }
    if kind == RefKind::Branch && !request.reset {
        check_fast_forward(&tx, ctx, request, &current).await?;
    }
    let done = write_move(&tx, ctx, ref_name, request, walk.as_ref()).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(done)
}
