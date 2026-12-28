use crate::auth::{
    bearer, mint_token, principal_ok, token_hash, Caller, Role, ANONYMOUS, OPEN_ORG,
};
use crate::cas::lock_project;
use crate::db::{db_err, scoped, set, Db};
use crate::hold::{self, Access};
use crate::invitation;
use crate::policy::{self, DEFAULT_PROTECTED, MAX_POLICY_BYTES};
use crate::server::App;
use crate::wire::{forbidden, last_owner, policy_invalid, unauthenticated, usage, SyncError};
use axum::http::HeaderMap;
use serde_json::{json, Map, Value};
use std::ops::DerefMut;
use tokio_postgres::Transaction;

const MAX_GRANT_SECONDS: u64 = 366 * 24 * 3600;
const MAX_PROTECTED: usize = 32;

pub(crate) fn owner(who: &Caller) -> Result<(), SyncError> {
    match who.role {
        Role::Owner => Ok(()),
        _ => Err(forbidden("this route needs the owner role")),
    }
}

pub(crate) async fn still_owner(
    tx: &Transaction<'_>,
    who: &Caller,
    project: &str,
) -> Result<(), SyncError> {
    if who.org == OPEN_ORG && who.actor == ANONYMOUS {
        return Ok(());
    }
    let held = tx
        .query_opt(
            "select 1 from members where project = $1 and principal = $2 and role = 'owner' \
             union all select 1 from grants where project = $1 and 'token:' || left(hash, 8) = $2 and role = 'owner' \
             and (expires_at is null or expires_at > now()) limit 1",
            &[&project, &who.actor],
        )
        .await
        .map_err(db_err)?;
    held.map(|_| ()).ok_or_else(unauthenticated)
}

pub async fn revoke_grants(
    tx: &Transaction<'_>,
    principal: &str,
    project: Option<&str>,
) -> Result<(), SyncError> {
    tx.execute(
        "with recursive doomed (hash, project) as ( \
         select hash, project from grants where created_by = $1 and ($2::text is null or project = $2) \
         union select g.hash, g.project from doomed d \
         join grants g on g.project = d.project and g.created_by = 'token:' || left(d.hash, 8)) \
         delete from grants g using doomed d where g.hash = d.hash",
        &[&principal, &project],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Leaving the last project of an org ends the sign-ins limited to it, and
/// leaving the last project of the server ends them all.
async fn end_member(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    principal: &str,
) -> Result<(), SyncError> {
    revoke_grants(tx, principal, Some(project)).await?;
    crate::device::lock_principal(tx, principal).await?;
    set(tx, "app.principal", principal).await?;
    let left = tx
        .query_one(
            "select count(*), count(*) filter (where org = $2) from members where principal = $1",
            &[&principal, &org],
        )
        .await
        .map_err(db_err)?;
    if left.get::<_, i64>(0) == 0 {
        crate::device::end_sign_ins(tx, principal).await
    } else if left.get::<_, i64>(1) == 0 {
        crate::device::end_limited(tx, principal, org).await
    } else {
        Ok(())
    }
}

pub(crate) struct Audit<'a> {
    pub project: &'a str,
    pub action: &'a str,
    pub target: &'a str,
    pub before: Option<String>,
    pub after: Option<String>,
    pub request_id: &'a str,
}

pub(crate) async fn record(
    tx: &Transaction<'_>,
    who: &Caller,
    entry: Audit<'_>,
) -> Result<(), SyncError> {
    tx.execute(
        "insert into audit (org, project, actor, action, target, before, after, request_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
        &[
            &who.org,
            &entry.project,
            &who.actor,
            &entry.action,
            &entry.target,
            &entry.before,
            &entry.after,
            &entry.request_id,
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

fn role_of(body: &Map<String, Value>) -> Result<Role, SyncError> {
    body.get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .ok_or_else(|| usage("`role` is owner, contributor, reviewer or ci"))
}

pub(crate) fn allow(body: &Map<String, Value>, fields: &[&str]) -> Result<(), SyncError> {
    match body
        .keys()
        .find(|key| *key != "v" && !fields.contains(&key.as_str()))
    {
        Some(key) => Err(usage(format!("unknown field `{key}`"))),
        None => Ok(()),
    }
}

pub async fn mint(
    app: &App,
    who: &Caller,
    project: &str,
    body: Map<String, Value>,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    owner(who)?;
    allow(&body, &["role", "expiresIn"])?;
    let role = role_of(&body)?;
    let lifetime = match body.get("expiresIn") {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|seconds| (1..=MAX_GRANT_SECONDS).contains(seconds))
                .ok_or_else(|| usage("`expiresIn` is 1 to 31622400 seconds"))? as f64,
        ),
    };
    let token = mint_token()?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    lock_project(&tx, project).await?;
    still_owner(&tx, who, project).await?;
    hold::require(&tx, project, Access::Write).await?;
    tx.execute(
        "insert into grants (hash, org, project, role, created_by, expires_at) \
         values ($1, $2, $3, $4, $5, now() + make_interval(secs => $6::float8))",
        &[
            &token_hash(&token),
            &who.org,
            &project,
            &role.as_str(),
            &who.actor,
            &lifetime,
        ],
    )
    .await
    .map_err(db_err)?;
    record(
        &tx,
        who,
        Audit {
            project,
            action: "member.token",
            target: "grant",
            before: None,
            after: Some(role.as_str().to_string()),
            request_id,
        },
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok((200, json!({"v": 1, "token": token})))
}

pub async fn members(app: &App, who: &Caller, project: &str) -> Result<(u16, Value), SyncError> {
    owner(who)?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let rows = tx
        .query(
            "select principal, role from members where project = $1 order by principal",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let members: Vec<Value> = rows
        .iter()
        .map(|row| json!({"principal": row.get::<_, String>(0), "role": row.get::<_, String>(1)}))
        .collect();
    Ok((200, json!({"v": 1, "members": members})))
}

async fn role_in(
    tx: &Transaction<'_>,
    project: &str,
    principal: &str,
) -> Result<Option<Role>, SyncError> {
    let row = tx
        .query_opt(
            "select role from members where project = $1 and principal = $2",
            &[&project, &principal],
        )
        .await
        .map_err(db_err)?;
    Ok(row.and_then(|row| Role::parse(row.get(0))))
}

async fn keeps_an_owner(
    tx: &Transaction<'_>,
    project: &str,
    principal: &str,
) -> Result<(), SyncError> {
    let others: i64 = tx
        .query_one(
            "select count(*) from members where project = $1 and role = 'owner' and principal <> $2 \
             and principal not like 'erased:%'",
            &[&project, &principal],
        )
        .await
        .map_err(db_err)?
        .get(0);
    if others == 0 {
        Err(last_owner())
    } else {
        Ok(())
    }
}

pub(crate) fn member_json(principal: &str, role: Role) -> String {
    json!({"principal": principal, "role": role.as_str()}).to_string()
}

pub async fn put_member(
    app: &App,
    who: &Caller,
    project: &str,
    principal: &str,
    body: Map<String, Value>,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    owner(who)?;
    allow(&body, &["role"])?;
    if !principal_ok(principal) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let role = role_of(&body)?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    lock_project(&tx, project).await?;
    still_owner(&tx, who, project).await?;
    hold::require(&tx, project, Access::Write).await?;
    let previous = role_in(&tx, project, principal).await?;
    if previous == Some(Role::Owner) && role != Role::Owner {
        keeps_an_owner(&tx, project, principal).await?;
        revoke_grants(&tx, principal, Some(project)).await?;
        invitation::withdraw_made_by(&tx, project, principal).await?;
    }
    tx.execute(
        "insert into members (org, project, principal, role) values ($1, $2, $3, $4) \
         on conflict (project, principal) do update set role = excluded.role",
        &[&who.org, &project, &principal, &role.as_str()],
    )
    .await
    .map_err(db_err)?;
    record(
        &tx,
        who,
        Audit {
            project,
            action: if previous.is_some() {
                "member.role"
            } else {
                "member.add"
            },
            target: "member",
            before: previous.map(|previous| member_json(principal, previous)),
            after: Some(member_json(principal, role)),
            request_id,
        },
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok((
        200,
        json!({"v": 1, "principal": principal, "role": role.as_str()}),
    ))
}

/// Cuts someone off, member or invited. That is no project write, so it goes on
/// while the project is frozen.
pub async fn remove_member(
    app: &App,
    who: &Caller,
    project: &str,
    principal: &str,
    request_id: &str,
) -> Result<(), SyncError> {
    owner(who)?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    lock_project(&tx, project).await?;
    still_owner(&tx, who, project).await?;
    hold::require(&tx, project, Access::Read).await?;
    let withdrawn = invitation::withdraw_for(&tx, project, principal).await?;
    invitation::withdraw_made_by(&tx, project, principal).await?;
    let Some(previous) = role_in(&tx, project, principal).await? else {
        if withdrawn {
            record(
                &tx,
                who,
                Audit {
                    project,
                    action: "member.uninvite",
                    target: "member",
                    before: Some(json!({"principal": principal}).to_string()),
                    after: None,
                    request_id,
                },
            )
            .await?;
        }
        return tx.commit().await.map_err(db_err);
    };
    if previous == Role::Owner {
        keeps_an_owner(&tx, project, principal).await?;
    }
    tx.execute(
        "delete from members where project = $1 and principal = $2",
        &[&project, &principal],
    )
    .await
    .map_err(db_err)?;
    end_member(&tx, &who.org, project, principal).await?;
    record(
        &tx,
        who,
        Audit {
            project,
            action: "member.remove",
            target: "member",
            before: Some(member_json(principal, previous)),
            after: None,
            request_id,
        },
    )
    .await?;
    tx.commit().await.map_err(db_err)
}

struct Stored {
    document: Value,
    protected: Vec<String>,
    retention_days: Option<i32>,
}

fn read_document(text: &str) -> Value {
    let mut document = serde_json::from_str(text).unwrap_or(Value::Null);
    policy::effective(&mut document);
    document
}

async fn stored(tx: &Transaction<'_>, project: &str) -> Result<Stored, SyncError> {
    let row = tx
        .query_opt(
            "select document, protected_refs, retention_days from policies where project = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    Ok(match row {
        Some(row) => Stored {
            document: read_document(row.get(0)),
            protected: row.get(1),
            retention_days: row.get(2),
        },
        None => Stored {
            document: json!({"v": 1}),
            protected: vec![DEFAULT_PROTECTED.to_string()],
            retention_days: None,
        },
    })
}

fn policy_body(stored: &Stored) -> Value {
    json!({
        "v": 1,
        "policy": stored.document,
        "protectedRefs": stored.protected,
        "retentionDays": stored.retention_days,
    })
}

pub async fn get_policy(app: &App, who: &Caller, project: &str) -> Result<(u16, Value), SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let current = stored(&tx, project).await?;
    tx.commit().await.map_err(db_err)?;
    Ok((200, policy_body(&current)))
}

fn protected_of(body: &Map<String, Value>) -> Result<Vec<String>, SyncError> {
    let Some(value) = body.get("protectedRefs") else {
        return Ok(vec![DEFAULT_PROTECTED.to_string()]);
    };
    value
        .as_array()
        .filter(|entries| entries.len() <= MAX_PROTECTED)
        .and_then(|entries| {
            entries
                .iter()
                .map(|entry| {
                    entry
                        .as_str()
                        .filter(|text| text.starts_with("branches/"))
                        .map(str::to_string)
                })
                .collect()
        })
        .ok_or_else(|| {
            policy_invalid(
                "protectedRefs",
                "protectedRefs holds at most 32 branches/ patterns",
            )
        })
}

pub async fn set_policy(
    app: &App,
    who: &Caller,
    project: &str,
    body: Map<String, Value>,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    owner(who)?;
    allow(&body, &["policy", "protectedRefs", "retentionDays"])?;
    let document = body
        .get("policy")
        .ok_or_else(|| usage("`policy` is required"))?;
    let text = document.to_string();
    if text.len() > MAX_POLICY_BYTES {
        return Err(policy_invalid("policy", "a policy is at most 64 KiB"));
    }
    let parsed = policy::accept(document)
        .map_err(|invalid| policy_invalid(&invalid.field, invalid.detail))?;
    let protected = protected_of(&body)?;
    let retention = match body.get("retentionDays") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|days| (1..=3650).contains(days))
                .and_then(|days| i32::try_from(days).ok())
                .ok_or_else(|| policy_invalid("retentionDays", "retentionDays is 1 to 3650"))?,
        ),
    };
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    lock_project(&tx, project).await?;
    still_owner(&tx, who, project).await?;
    hold::require(&tx, project, Access::Write).await?;
    let before = stored(&tx, project).await?;
    tx.execute(
        "insert into policies (org, project, document, protected_refs, retention_days, updated_by) \
         values ($1, $2, $3, $4, $5, $6) on conflict (project) do update set document = excluded.document, \
         protected_refs = excluded.protected_refs, retention_days = excluded.retention_days, \
         updated_by = excluded.updated_by, updated_at = now()",
        &[&who.org, &project, &text, &protected, &retention, &who.actor],
    )
    .await
    .map_err(db_err)?;
    let rules = (parsed, protected);
    crate::landing::spend_protected(&tx, &who.org, project, &rules).await?;
    tx.execute(
        "delete from verified_landings where project = $1",
        &[&project],
    )
    .await
    .map_err(db_err)?;
    let after = Stored {
        document: document.clone(),
        protected: rules.1,
        retention_days: retention,
    };
    record(
        &tx,
        who,
        Audit {
            project,
            action: "policy.set",
            target: "policy",
            before: Some(policy_body(&before).to_string()),
            after: Some(policy_body(&after).to_string()),
            request_id,
        },
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok((200, policy_body(&after)))
}

pub async fn revoke(db: &Db, headers: &HeaderMap) -> Result<(), SyncError> {
    let hash = token_hash(bearer(headers).ok_or_else(unauthenticated)?);
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    set(&tx, "app.token_hash", &hash).await?;
    let grant = tx
        .query_opt("select org from grants where hash = $1", &[&hash])
        .await
        .map_err(db_err)?;
    if let Some(row) = grant {
        set(&tx, "app.org", row.get(0)).await?;
        tx.execute("delete from grants where hash = $1", &[&hash])
            .await
            .map_err(db_err)?;
        return tx.commit().await.map_err(db_err);
    }
    tx.commit().await.map_err(db_err)?;
    let session = crate::auth::session(db, headers).await?;
    crate::device::revoke(db, &session).await
}
