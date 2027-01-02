use crate::auth::{ask, still, Caller, Role};
use crate::db::{db_err, scoped, set, Db, RefState};
use crate::hold::{self, Access};
use crate::landing::{self, Audited};
use crate::locks;
use crate::merge;
use crate::policy::{self, Policy};
use crate::records::{self, Records};
use crate::refname::RefKind;
use crate::s3::ObjectStore;
use crate::wire::{
    cas_conflict, closure_missing, code_not_syncable, decision_invalid, draft_not_syncable,
    forbidden, is_hash, kind_mismatch, promised_invalid, promised_uploaded, usage, SyncError,
};
use napl_store::store_hash::{object_name, ObjectKind};
use std::collections::{HashMap, HashSet};
use tokio_postgres::Transaction;

/// A question about many names asks for each of them alone, by the whole key:
/// `offset 0` keeps the planner from joining the names to all of a project at
/// once. The project of an edge is a sub-select, so that the planner takes it
/// for a project of average size, also for one its statistics have not seen,
/// and reads by name rather than everything the project holds. So what a walk
/// costs hangs on what it walks.
const WALK_SQL: &str = "
with recursive walk (hash) as (
    select $2::text
    union
    select e.dst from walk w
    cross join lateral (
        select x.dst from edges x
        where x.project = (select $1::text) and x.src = w.hash and not x.promisable
        offset 0
    ) e
    where not exists (select 1 from closed c where c.project = (select $1::text) and c.hash = w.hash offset 0)
)
select w.hash, (select o.kind from objects o where o.project = (select $1::text) and o.hash = w.hash)
from walk w";

/// The stored blobs that a tree names as code and nothing names otherwise, among
/// those the walked trees name and those the move names itself, looked for by
/// these names.
const CODE_SQL: &str = "
select o.hash, o.size from objects o
where o.project = (select $1::text) and o.kind = 'blob' and o.hash <> $4
    and o.hash = any (array(
        select e.dst from unnest($2::text[]) t (hash)
        cross join lateral (
            select x.dst from edges x
            where x.project = (select $1::text) and x.src = t.hash and x.role = 'code'
            offset 0
        ) e
        union
        select unnest($3::text[])
    ))
    and exists (
        select 1 from edges x where x.project = (select $1::text) and x.dst = o.hash and x.role = 'code' offset 0
    )
    and not exists (
        select 1 from edges x where x.project = (select $1::text) and x.dst = o.hash and x.role <> 'code' offset 0
    )
order by o.hash";

/// The same blobs, looked for among those the project has stored. On a project
/// with nothing complete yet these are the ones the move brought, while its
/// trees name all its code, of which nothing is stored.
const CODE_STORED_SQL: &str = "
select o.hash, o.size from objects o
where o.project = (select $1::text) and o.kind = 'blob' and o.hash <> $4
    and exists (
        select 1 from edges x
        where x.project = (select $1::text) and x.dst = o.hash and x.role = 'code'
            and (o.hash = any($3) or x.src = any($2))
        offset 0
    )
    and not exists (
        select 1 from edges x where x.project = (select $1::text) and x.dst = o.hash and x.role <> 'code' offset 0
    )
order by o.hash";

const NOTHING_COMPLETE_SQL: &str = "select not exists (select 1 from closed where project = $1)";

const CODE_NAMED_SQL: &str = "
select exists (select 1 from edges where project = $1 and dst = $2 and role = 'code')
    and not exists (select 1 from edges where project = $1 and dst = $2 and role <> 'code')";

const DESCENDS_SQL: &str = "
with recursive anc (hash) as (
    select $2::text
    union
    select e.dst from anc a
    cross join lateral (
        select x.dst from edges x
        where x.project = (select $1::text) and x.src = a.hash and x.role in ('parent', 'event', 'event-parent')
        offset 0
    ) e
), goal (hash) as (
    select coalesce((select dst from edges where project = (select $1::text) and src = $3 and role = 'event'), $3::text)
), own (hash) as (
    select coalesce((select dst from edges where project = (select $1::text) and src = $2 and role = 'event'), $2::text)
)
select exists (select 1 from anc a, goal g, own o where a.hash = g.hash and g.hash <> o.hash)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasRequest {
    pub expected: Option<String>,
    pub next: Option<String>,
    pub closure: Vec<String>,
    pub promised: Vec<String>,
    pub decisions: Vec<String>,
    pub reason: Option<String>,
    pub reset: bool,
    pub records: Option<Records>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasContext {
    pub project: String,
    pub org: String,
    pub actor: String,
    pub role: Role,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasOk {
    pub value: Option<String>,
    pub version: i64,
}

fn dedupe(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .collect()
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

pub struct Walk {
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

    fn of_kind(&self, wanted: &str) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|(_, kind)| kind.as_deref() == Some(wanted))
            .map(|(hash, _)| hash.clone())
            .collect()
    }
}

/// How many edges a name has is a guess from statistics that may be older than
/// everything a push brought. A high guess reads the whole table for each name,
/// so until the transaction ends no table is read through where an index can
/// answer.
pub(crate) async fn by_name(tx: &Transaction<'_>) -> Result<(), SyncError> {
    set(tx, "enable_seqscan", "off").await
}

async fn walk_from(tx: &Transaction<'_>, project: &str, next: &str) -> Result<Walk, SyncError> {
    by_name(tx).await?;
    let rows = tx
        .query(WALK_SQL, &[&project, &next])
        .await
        .map_err(db_err)?;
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
    let mut missing: Vec<String> = wanted
        .iter()
        .filter(|name| !kinds.contains_key(*name))
        .cloned()
        .collect();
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
            return Err(decision_invalid(format!(
                "{decision} is not a decision object"
            )));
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
    let walked: HashSet<&String> = walk
        .into_iter()
        .flat_map(|walk| walk.nodes.iter().map(|(hash, _)| hash))
        .collect();
    let reached: Vec<String> = promised
        .iter()
        .filter(|hash| walked.contains(hash))
        .cloned()
        .collect();
    if !reached.is_empty() {
        return Err(promised_invalid(&reached));
    }
    let stored: Vec<String> = kinds_of(tx, &ctx.project, &promised)
        .await?
        .into_keys()
        .collect();
    if stored.is_empty() {
        Ok(())
    } else {
        Err(promised_uploaded(&sorted(stored)))
    }
}

fn policy_of(listed: &Records) -> Option<String> {
    let named = listed.get(records::POLICY)?.first()?;
    is_hash(named).then(|| named.clone())
}

/// The blobs that refs keep as their policy, and those `moving` would. No edge
/// names them, and what they hold is no code.
async fn policy_blobs(
    tx: &Transaction<'_>,
    project: &str,
    moving: Option<&Records>,
) -> Result<HashSet<String>, SyncError> {
    let rows = tx
        .query(
            "select records from refs where project = $1 and records is not null",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    let mut kept: HashSet<String> = moving.and_then(policy_of).into_iter().collect();
    for row in &rows {
        kept.extend(policy_of(&records::read_text(row.get(0))?));
    }
    Ok(kept)
}

/// Whether a tree names this blob as code and nothing names it otherwise.
pub async fn names_only_as_code(
    tx: &Transaction<'_>,
    project: &str,
    name: &str,
) -> Result<bool, SyncError> {
    if name == object_name(ObjectKind::Blob, b"") {
        return Ok(false);
    }
    let row = tx
        .query_one(CODE_NAMED_SQL, &[&project, &name])
        .await
        .map_err(db_err)?;
    Ok(row.get(0) && !policy_blobs(tx, project, None).await?.contains(name))
}

/// Deletes the rows of the blobs among `names` that are still code and nothing
/// else, and says which went. The byte count is locked first, so an upload that
/// names one of them otherwise is seen here or comes after.
pub async fn remove_code(
    tx: &Transaction<'_>,
    project: &str,
    names: &[String],
) -> Result<Vec<String>, SyncError> {
    tx.execute(
        "select 1 from project_usage where project = $1 for update",
        &[&project],
    )
    .await
    .map_err(db_err)?;
    let kept = policy_blobs(tx, project, None).await?;
    let names: Vec<&String> = names.iter().filter(|name| !kept.contains(*name)).collect();
    let gone: Vec<String> = tx
        .query(
            "delete from objects o where o.project = $1 and o.hash = any($2) and o.kind = 'blob' \
             and not exists (select 1 from edges x where x.project = (select $1::text) and x.dst = o.hash \
             and x.role <> 'code' offset 0) returning o.hash",
            &[&project, &names],
        )
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    tx.execute(
        "delete from closed where project = $1 and hash = any($2)",
        &[&project, &gone],
    )
    .await
    .map_err(db_err)?;
    Ok(gone)
}

/// Refuses a move whose closure reaches a stored blob by a `code` edge only,
/// promised or not.
async fn check_code(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    request: &CasRequest,
    walk: Option<&Walk>,
) -> Result<(), SyncError> {
    let trees = walk.map(|walk| walk.of_kind("tree")).unwrap_or_default();
    let named: Vec<&String> = request.closure.iter().chain(&request.promised).collect();
    if trees.is_empty() && named.is_empty() {
        return Ok(());
    }
    let empty = object_name(ObjectKind::Blob, b"");
    by_name(tx).await?;
    let nothing_complete: bool = tx
        .query_one(NOTHING_COMPLETE_SQL, &[&ctx.project])
        .await
        .map_err(db_err)?
        .get(0);
    let code = if nothing_complete {
        CODE_STORED_SQL
    } else {
        CODE_SQL
    };
    let rows = tx
        .query(code, &[&ctx.project, &trees, &named, &empty])
        .await
        .map_err(db_err)?;
    let mut found: Vec<(String, i32)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    if found.is_empty() {
        return Ok(());
    }
    let kept = policy_blobs(tx, &ctx.project, request.records.as_ref()).await?;
    found.retain(|(name, _)| !kept.contains(name));
    if found.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = found.iter().map(|(name, _)| name.clone()).collect();
    let mut refused = code_not_syncable(&names);
    refused.refused_size = Some(
        found
            .iter()
            .map(|(_, size)| u64::try_from(*size).unwrap_or_default())
            .sum(),
    );
    Err(refused)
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
        Some(found) => Err(kind_mismatch(format!(
            "{label} points at a {wanted}, not a {found}"
        ))),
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
        unapproved.extend(
            proposals
                .into_iter()
                .filter(|hash| !approved.contains(hash)),
        );
    }
    if let (RefKind::Proposal, Some(next)) = (kind, &request.next) {
        if !named_by_decisions(tx, ctx, next, &request.decisions).await?
            && !unapproved.contains(next)
        {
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

async fn descends(
    tx: &Transaction<'_>,
    project: &str,
    next: &str,
    expected: &str,
) -> Result<bool, SyncError> {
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
    current: &RefState,
) -> Result<(), SyncError> {
    let non_ff = || {
        cas_conflict(
            current.value.as_deref(),
            current.version,
            "non-fast-forward",
        )
    };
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

pub async fn stored_policy(
    tx: &Transaction<'_>,
    project: &str,
) -> Result<(Policy, Vec<String>), SyncError> {
    let row = tx
        .query_opt(
            "select document, protected_refs from policies where project = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok((
            Policy::default(),
            vec![policy::DEFAULT_PROTECTED.to_string()],
        ));
    };
    let document: String = row.get(0);
    let parsed = serde_json::from_str(&document)
        .ok()
        .and_then(|value| policy::parse(&value).ok())
        .ok_or_else(|| db_err("the stored policy does not parse"))?;
    Ok((parsed, row.get(1)))
}

async fn check_policy(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    ref_name: &str,
    request: &CasRequest,
    rules: &(Policy, Vec<String>),
    version: i64,
    audited: Option<&Audited>,
) -> Result<(), SyncError> {
    if !landing::enforced(ref_name, rules) {
        return Ok(());
    }
    if request.reset {
        if ctx.role != Role::Owner {
            return Err(forbidden("only an owner may reset a protected ref"));
        }
        let heads: Vec<String> = request.next.iter().cloned().collect();
        return landing::spend_history(tx, &ctx.org, &ctx.project, &heads).await;
    }
    if request.next.is_none() {
        return Ok(());
    }
    landing::admit(tx, ctx, &rules.0, version, audited).await
}

pub async fn write_move(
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
        "insert into refs (org, project, name, value, version, updated_by, updated_at) \
         values ($1, $2, $3, $4, $5, $6, now()) \
         on conflict (project, name) do update set value = excluded.value, version = excluded.version, \
         updated_by = excluded.updated_by, updated_at = excluded.updated_at",
        &[&ctx.org, project, &ref_name, &request.next, &version, &ctx.actor],
    )
    .await
    .map_err(db_err)?;
    if request.next.is_none() {
        tx.execute(
            "update refs set records = null where project = $1 and name = $2",
            &[project, &ref_name],
        )
        .await
        .map_err(db_err)?;
    } else if let Some(listed) = &request.records {
        write_records(tx, project, ref_name, listed).await?;
    }
    tx.execute(
        "insert into events (org, project, version, ref, before, after, reset, request_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
        &[
            &ctx.org,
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
    let action = if request.reset {
        "ref.reset"
    } else {
        "ref.cas"
    };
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
            "insert into move_decisions (org, project, version, decision) select $1, $2, $3, unnest($4::text[]) \
             on conflict do nothing",
            &[&ctx.org, project, &version, &request.decisions],
        )
        .await
        .map_err(db_err)?;
    }
    mark_complete(tx, ctx, walk).await?;
    Ok(CasOk {
        value: request.next.clone(),
        version,
    })
}

async fn write_records(
    tx: &Transaction<'_>,
    project: &str,
    ref_name: &str,
    listed: &Records,
) -> Result<(), SyncError> {
    let text = records::stored_text(listed)?;
    tx.execute(
        "update refs set records = $3 where project = $1 and name = $2",
        &[&project, &ref_name, &text],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn check_records(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    kind: RefKind,
    request: &CasRequest,
) -> Result<(), SyncError> {
    let Some(listed) = &request.records else {
        return Ok(());
    };
    if kind != RefKind::Branch {
        return Err(usage("`records` goes with a branch"));
    }
    records::check(tx, &ctx.project, listed).await
}

fn carries_records_only(kind: RefKind, request: &CasRequest) -> bool {
    kind == RefKind::Branch
        && !request.reset
        && request.records.is_some()
        && request.next.is_some()
        && request.next == request.expected
}

/// Judges the objects a move brings: all there, no code among them, promised as
/// they may be, of the kind the ref wants and no draft among them.
async fn judge_objects(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    kind: RefKind,
    request: &CasRequest,
) -> Result<Option<Walk>, SyncError> {
    let walk = check_presence(tx, ctx, request).await?;
    check_code(tx, ctx, request, walk.as_ref()).await?;
    check_promised(tx, ctx, request, walk.as_ref()).await?;
    if let (Some(next), Some(walk)) = (&request.next, &walk) {
        check_kind(kind, next, walk)?;
        check_drafts(tx, ctx, kind, request, walk).await?;
    }
    Ok(walk)
}

/// Records which objects are complete, so that no later walk goes into them.
async fn mark_complete(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    walk: Option<&Walk>,
) -> Result<(), SyncError> {
    let Some(walk) = walk else {
        return Ok(());
    };
    let nodes: Vec<&String> = walk.nodes.iter().map(|(hash, _)| hash).collect();
    tx.execute(
        "insert into closed (org, project, hash) select $1, $2, unnest($3::text[]) on conflict do nothing",
        &[&ctx.org, &ctx.project, &nodes],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Walks the objects of a move once before the move holds anything, which is
/// the long part of a first push, and marks them complete. The move then judges
/// them again, in no time. Only `gc` takes a mark away or an object, and it
/// waits for the same turn.
async fn prepare(
    db: &Db,
    who: &Caller,
    ctx: &CasContext,
    kind: RefKind,
    request: &CasRequest,
) -> Result<(), SyncError> {
    if request.next.is_none() {
        return Ok(());
    }
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    locks::turn(&tx, &ctx.project).await?;
    ask(&tx, who, &ctx.project, Role::moves_refs).await?;
    hold::require(&tx, &ctx.project, Access::Write).await?;
    let walk = judge_objects(&tx, ctx, kind, request).await?;
    mark_complete(&tx, ctx, walk.as_ref()).await?;
    still(&tx, who, &ctx.project, Role::moves_refs).await?;
    tx.commit().await.map_err(db_err)
}

/// Opens the transaction of a move: takes the project's row, asks whether the
/// caller is still let in, and answers with the role they have now. The role
/// cannot change before the move ends, since that takes the same row; whether
/// the caller is let in can, so the move asks once more before it commits.
async fn opened(
    tx: &Transaction<'_>,
    who: &Caller,
    ctx: &CasContext,
) -> Result<CasContext, SyncError> {
    locks::project_in_turn(tx, &ctx.project).await?;
    let role = ask(tx, who, &ctx.project, Role::moves_refs).await?;
    hold::require(tx, &ctx.project, Access::Write).await?;
    Ok(CasContext {
        role,
        ..ctx.clone()
    })
}

async fn set_records(
    db: &Db,
    who: &Caller,
    ctx: &CasContext,
    ref_name: &str,
    request: &CasRequest,
) -> Result<CasOk, SyncError> {
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    let ctx = &opened(&tx, who, ctx).await?;
    let current = current_ref(&tx, &ctx.project, ref_name).await?;
    if current.value != request.expected {
        return Err(cas_conflict(
            current.value.as_deref(),
            current.version,
            "stale-expected",
        ));
    }
    check_code(&tx, ctx, request, None).await?;
    check_records(&tx, ctx, RefKind::Branch, request).await?;
    let listed = request.records.clone().unwrap_or_default();
    write_records(&tx, &ctx.project, ref_name, &listed).await?;
    tx.execute(
        "insert into audit (org, project, actor, action, target, after, request_id) \
         values ($1, $2, $3, 'records.set', $4, $5, $6)",
        &[
            &ctx.org,
            &ctx.project,
            &ctx.actor,
            &ref_name,
            &current.value,
            &ctx.request_id,
        ],
    )
    .await
    .map_err(db_err)?;
    still(&tx, who, &ctx.project, Role::moves_refs).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(CasOk {
        value: current.value,
        version: current.version,
    })
}

pub async fn current_ref(
    tx: &Transaction<'_>,
    project: &str,
    name: &str,
) -> Result<RefState, SyncError> {
    let row = tx
        .query_opt(
            "select value, version from refs where project = $1 and name = $2",
            &[&project, &name],
        )
        .await
        .map_err(db_err)?;
    Ok(match row {
        Some(row) => RefState {
            value: row.get(0),
            version: row.get(1),
        },
        None => RefState {
            value: None,
            version: 0,
        },
    })
}

pub async fn cas(
    db: &Db,
    store: &ObjectStore,
    who: &Caller,
    ctx: &CasContext,
    ref_name: &str,
    kind: RefKind,
    request: &CasRequest,
) -> Result<CasOk, SyncError> {
    if request.expected.is_none() && request.next.is_none() {
        return Err(usage(
            "a CAS that moves nothing: expected and next are both null",
        ));
    }
    if carries_records_only(kind, request) {
        return set_records(db, who, ctx, ref_name, request).await;
    }
    prepare(db, who, ctx, kind, request).await?;
    let audited = landing::audit(db, store, ctx, ref_name, kind, request).await?;
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    let ctx = &opened(&tx, who, ctx).await?;
    let walk = judge_objects(&tx, ctx, kind, request).await?;
    let rules = stored_policy(&tx, &ctx.project).await?;
    let current = current_ref(&tx, &ctx.project, ref_name).await?;
    if current.value != request.expected {
        return Err(cas_conflict(
            current.value.as_deref(),
            current.version,
            "stale-expected",
        ));
    }
    if kind == RefKind::Branch && !request.reset {
        check_fast_forward(&tx, ctx, request, &current).await?;
    }
    check_records(&tx, ctx, kind, request).await?;
    check_policy(
        &tx,
        ctx,
        ref_name,
        request,
        &rules,
        current.version,
        audited.as_ref(),
    )
    .await?;
    let done = write_move(&tx, ctx, ref_name, request, walk.as_ref()).await?;
    merge::owe(&tx, &ctx.org, &ctx.project, done.version).await?;
    still(&tx, who, &ctx.project, Role::moves_refs).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(done)
}
