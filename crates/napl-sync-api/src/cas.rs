use crate::auth::Role;
use crate::db::{db_err, scoped, Db, RefState};
use crate::policy::{self, Candidate, Policy};
use crate::refname::RefKind;
use crate::wire::{
    cas_conflict, closure_missing, decision_invalid, draft_not_syncable, forbidden, kind_mismatch,
    policy_unsatisfied, promised_invalid, promised_uploaded, usage, SyncError,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use tokio_postgres::Transaction;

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
    join edges e on e.project = $1 and e.src = a.hash and e.role in ('parent', 'event', 'event-parent')
), goal (hash) as (
    select coalesce((select dst from edges where project = $1 and src = $3 and role = 'event'), $3::text)
), own (hash) as (
    select coalesce((select dst from edges where project = $1 and src = $2 and role = 'event'), $2::text)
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
    raw_sync: bool,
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
    if raw_sync {
        return Ok(());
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

async fn candidates(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    request: &CasRequest,
    next: &str,
) -> Result<Vec<Candidate>, SyncError> {
    let uploader = tx
        .query_opt(
            "select uploaded_by from objects where project = $1 and hash = $2",
            &[&ctx.project, &next],
        )
        .await
        .map_err(db_err)?;
    let mut authors = vec![ctx.actor.clone()];
    authors.extend(uploader.map(|row| row.get::<_, String>(0)));
    let rows = tx
        .query(
            "select u.principal, m.role from decisions d \
             join decision_uploads u on u.project = d.project and u.hash = d.hash \
             left join members m on m.project = d.project and m.principal = u.principal \
             where d.project = $1 and d.hash = any($2) and d.outcome = 'approved' and d.subject_kind = 'proposal'",
            &[&ctx.project, &request.decisions],
        )
        .await
        .map_err(db_err)?;
    Ok(rows
        .iter()
        .map(|row| {
            let principal: String = row.get(0);
            Candidate {
                is_author: authors.contains(&principal),
                role: row
                    .get::<_, Option<String>>(1)
                    .as_deref()
                    .and_then(Role::parse),
                principal,
            }
        })
        .collect())
}

async fn check_policy(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    ref_name: &str,
    request: &CasRequest,
    rules: &(Policy, Vec<String>),
) -> Result<(), SyncError> {
    let (rules, protected) = rules;
    if !rules.requires_independent_approval()
        || !protected.iter().any(|p| policy::ref_matches(p, ref_name))
    {
        return Ok(());
    }
    if request.reset {
        return match ctx.role {
            Role::Owner => Ok(()),
            _ => Err(forbidden("only an owner may reset a protected ref")),
        };
    }
    let Some(next) = &request.next else {
        return Ok(());
    };
    let satisfied = rules.satisfied_by(&candidates(tx, ctx, request, next).await?);
    if satisfied.len() >= rules.min_approvals {
        return Ok(());
    }
    Err(policy_unsatisfied(json!({
        "mode": rules.mode,
        "minApprovals": rules.min_approvals,
        "approvers": rules.approver_names,
        "satisfiedBy": satisfied,
    })))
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
    if let Some(walk) = walk {
        let nodes: Vec<String> = walk.nodes.iter().map(|(hash, _)| hash.clone()).collect();
        tx.execute(
            "insert into closed (org, project, hash) select $1, $2, unnest($3::text[]) on conflict do nothing",
            &[&ctx.org, project, &nodes],
        )
        .await
        .map_err(db_err)?;
    }
    Ok(CasOk {
        value: request.next.clone(),
        version,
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

pub async fn lock_project(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    tx.query_one(
        "select version from projects where id = $1 for update",
        &[&project],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub async fn cas(
    db: &Db,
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
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    lock_project(&tx, &ctx.project).await?;
    let walk = check_presence(&tx, ctx, request).await?;
    let rules = stored_policy(&tx, &ctx.project).await?;
    check_promised(&tx, ctx, request, walk.as_ref(), rules.0.raw_sync).await?;
    if let (Some(next), Some(walk)) = (&request.next, &walk) {
        check_kind(kind, next, walk)?;
        check_drafts(&tx, ctx, kind, request, walk).await?;
    }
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
    check_policy(&tx, ctx, ref_name, request, &rules).await?;
    let done = write_move(&tx, ctx, ref_name, request, walk.as_ref()).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(done)
}
