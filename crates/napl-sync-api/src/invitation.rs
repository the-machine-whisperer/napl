use crate::auth::{mint_token, principal_ok, token_hash, Caller, Role};
use crate::cas::lock_project;
use crate::db::{db_err, scoped, set, Db};
use crate::hold::{self, Access};
use crate::server::App;
use crate::tenancy::{allow, member_json, owner, record, still_owner, Audit};
use crate::wire::{forbidden, slow_down, usage, SyncError};
use serde_json::{json, Map, Value};
use std::ops::DerefMut;
use tokio_postgres::Transaction;

pub const INVITATION_SECONDS: i64 = 7 * 24 * 3600;
const OPEN_PER_PROJECT: i64 = 100;

struct Invitation {
    org: String,
    project: String,
    principal: String,
    role: Role,
    invited_by: Option<String>,
}

/// What the holder of an open link has to show besides the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    SignedIn,
    Link,
    SignInFirst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub project: String,
    pub principal: String,
    pub role: Role,
    pub member: bool,
    pub invited_by: Option<String>,
    pub frozen: bool,
    pub proof: Proof,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Accepted {
    Joined {
        project: String,
        principal: String,
        role: Role,
        terminal: bool,
    },
    Gone,
    NoCode,
    SignInFirst,
    Code(SyncError),
}

pub fn url(public_url: &str, token: &str) -> String {
    format!(
        "{}/app/approve?invitation={token}",
        public_url.trim_end_matches('/')
    )
}

/// Stores the hash of a link. A project holds one open invitation per
/// principal, so inviting again ends the earlier link.
pub(crate) async fn put(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    principal: &str,
    role: Role,
    invited_by: Option<&str>,
    token: &str,
) -> Result<(), SyncError> {
    tx.execute(
        "insert into invitations (hash, org, project, principal, role, invited_by, expires_at) \
         values ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7::float8)) \
         on conflict (project, principal) do update set hash = excluded.hash, role = excluded.role, \
         invited_by = excluded.invited_by, expires_at = excluded.expires_at",
        &[
            &token_hash(token),
            &org,
            &project,
            &principal,
            &role.as_str(),
            &invited_by,
            &(INVITATION_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub(crate) async fn withdraw_for(
    tx: &Transaction<'_>,
    project: &str,
    principal: &str,
) -> Result<bool, SyncError> {
    let withdrawn = tx
        .execute(
            "delete from invitations where project = $1 and principal = $2",
            &[&project, &principal],
        )
        .await
        .map_err(db_err)?;
    Ok(withdrawn > 0)
}

pub(crate) async fn withdraw_made_by(
    tx: &Transaction<'_>,
    project: &str,
    inviter: &str,
) -> Result<(), SyncError> {
    tx.execute(
        "delete from invitations where project = $1 and invited_by = $2",
        &[&project, &inviter],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub async fn invite(
    app: &App,
    who: &Caller,
    project: &str,
    body: Map<String, Value>,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    owner(who)?;
    if !who.is_person() {
        return Err(forbidden("an invitation is made by a signed-in owner"));
    }
    allow(&body, &["principal", "role"])?;
    let principal = body
        .get("principal")
        .and_then(Value::as_str)
        .filter(|principal| principal_ok(principal))
        .ok_or_else(|| usage("`principal` is 1 to 128 letters, digits and . _ @ -"))?;
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .filter(|role| *role != Role::Ci)
        .ok_or_else(|| usage("`role` is owner, contributor or reviewer"))?;
    let token = mint_token()?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    lock_project(&tx, project).await?;
    still_owner(&tx, who, project).await?;
    hold::require(&tx, project, Access::Write).await?;
    let open: i64 = tx
        .query_one(
            "select count(*) from invitations where project = $1 and principal <> $2 and expires_at > now()",
            &[&project, &principal],
        )
        .await
        .map_err(db_err)?
        .get(0);
    if open >= OPEN_PER_PROJECT {
        return Err(slow_down(429));
    }
    put(
        &tx,
        &who.org,
        project,
        principal,
        role,
        Some(&who.actor),
        &token,
    )
    .await?;
    record(
        &tx,
        who,
        Audit {
            project,
            action: "member.invite",
            target: "member",
            before: None,
            after: Some(member_json(principal, role)),
            request_id,
        },
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok((
        200,
        json!({"v": 1, "url": url(&app.settings.public_url, &token), "expiresIn": INVITATION_SECONDS}),
    ))
}

async fn find(
    tx: &Transaction<'_>,
    hash: &str,
    lock: bool,
) -> Result<Option<Invitation>, SyncError> {
    set(tx, "app.token_hash", hash).await?;
    let lock = if lock { " for update" } else { "" };
    let row = tx
        .query_opt(
            &format!(
                "select org, project, principal, role, invited_by from invitations \
                 where hash = $1 and expires_at > now(){lock}"
            ),
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    Ok(row.and_then(|row| {
        Some(Invitation {
            org: row.get(0),
            project: row.get(1),
            principal: row.get(2),
            role: Role::parse(row.get(3))?,
            invited_by: row.get(4),
        })
    }))
}

async fn role_of(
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

async fn inviter_still_owns(
    tx: &Transaction<'_>,
    invitation: &Invitation,
) -> Result<bool, SyncError> {
    match &invitation.invited_by {
        None => Ok(true),
        Some(inviter) => Ok(role_of(tx, &invitation.project, inviter).await? == Some(Role::Owner)),
    }
}

async fn projects_of(
    tx: &Transaction<'_>,
    principal: &str,
    owned_only: bool,
) -> Result<Vec<String>, SyncError> {
    set(tx, "app.principal", principal).await?;
    let rows = tx
        .query(
            "select project from members where principal = $1 and (not $2 or role = 'owner')",
            &[&principal, &owned_only],
        )
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// A principal is one name across every project of the server. A link alone
/// signs a name in only when that opens nothing its inviter does not already
/// control: nobody is signed in under it now, and every project it belongs to
/// is one the inviter owns. The operator controls them all.
async fn link_suffices(tx: &Transaction<'_>, invitation: &Invitation) -> Result<bool, SyncError> {
    let signed_in: bool = tx
        .query_one(
            "select exists (select 1 from refresh_tokens where principal = $1 and not used and expires_at > now())",
            &[&invitation.principal],
        )
        .await
        .map_err(db_err)?
        .get(0);
    if signed_in {
        return Ok(false);
    }
    let Some(inviter) = &invitation.invited_by else {
        return Ok(true);
    };
    let theirs = projects_of(tx, &invitation.principal, false).await?;
    let owned = projects_of(tx, inviter, true).await?;
    Ok(theirs.iter().all(|project| owned.contains(project)))
}

async fn proof(
    tx: &Transaction<'_>,
    invitation: &Invitation,
    signed_in: Option<&str>,
) -> Result<Proof, SyncError> {
    if signed_in == Some(invitation.principal.as_str()) {
        Ok(Proof::SignedIn)
    } else if link_suffices(tx, invitation).await? {
        Ok(Proof::Link)
    } else {
        Ok(Proof::SignInFirst)
    }
}

/// Reads what a link offers and spends nothing.
pub async fn preview(
    db: &Db,
    token: &str,
    signed_in: Option<&str>,
) -> Result<Option<Shown>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let Some(found) = find(&tx, &token_hash(token), false).await? else {
        return Ok(None);
    };
    set(&tx, "app.org", &found.org).await?;
    if !inviter_still_owns(&tx, &found).await? {
        return Ok(None);
    }
    let held = hold::require(&tx, &found.project, Access::Read).await?;
    let current = role_of(&tx, &found.project, &found.principal).await?;
    let proof = proof(&tx, &found, signed_in).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Some(Shown {
        role: current.unwrap_or(found.role),
        member: current.is_some(),
        frozen: held.frozen,
        proof,
        project: found.project,
        principal: found.principal,
        invited_by: found.invited_by,
    }))
}

/// Spends the link: approves the code as its principal, makes the principal a
/// member and writes the audit row, or changes nothing but the count of wrong
/// codes.
pub async fn accept(
    db: &Db,
    token: &str,
    code: &str,
    signed_in: Option<&str>,
    request_id: &str,
) -> Result<Accepted, SyncError> {
    let hash = token_hash(token);
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let Some(found) = find(&tx, &hash, false).await? else {
        return Ok(Accepted::Gone);
    };
    set(&tx, "app.org", &found.org).await?;
    lock_project(&tx, &found.project).await?;
    hold::require(&tx, &found.project, Access::Write).await?;
    let Some(found) = find(&tx, &hash, true).await? else {
        return Ok(Accepted::Gone);
    };
    if !inviter_still_owns(&tx, &found).await? {
        return Ok(Accepted::Gone);
    }
    tx.execute(
        "select pg_advisory_xact_lock(hashtext($1))",
        &[&found.principal],
    )
    .await
    .map_err(db_err)?;
    let proven = match proof(&tx, &found, signed_in).await? {
        Proof::SignedIn => true,
        Proof::Link => false,
        Proof::SignInFirst => return Ok(Accepted::SignInFirst),
    };
    let terminal = !code.trim().is_empty();
    if !terminal && !proven {
        return Ok(Accepted::NoCode);
    }
    if terminal {
        if let Err(refused) = crate::device::approve_in(&tx, code, &found.principal).await? {
            tx.commit().await.map_err(db_err)?;
            return Ok(Accepted::Code(refused));
        }
    }
    let role = join(&tx, &hash, &found, request_id).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Accepted::Joined {
        project: found.project,
        principal: found.principal,
        role,
        terminal,
    })
}

async fn join(
    tx: &Transaction<'_>,
    hash: &str,
    found: &Invitation,
    request_id: &str,
) -> Result<Role, SyncError> {
    tx.execute("delete from invitations where hash = $1", &[&hash])
        .await
        .map_err(db_err)?;
    tx.execute(
        "insert into principals (id) values ($1) on conflict do nothing",
        &[&found.principal],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "insert into members (org, project, principal, role) values ($1, $2, $3, $4) \
         on conflict (project, principal) do nothing",
        &[
            &found.org,
            &found.project,
            &found.principal,
            &found.role.as_str(),
        ],
    )
    .await
    .map_err(db_err)?;
    let role = role_of(tx, &found.project, &found.principal)
        .await?
        .unwrap_or(found.role);
    let who = Caller {
        org: found.org.clone(),
        actor: found.principal.clone(),
        role,
    };
    record(
        tx,
        &who,
        Audit {
            project: &found.project,
            action: "member.join",
            target: "member",
            before: None,
            after: Some(
                json!({"principal": found.principal, "role": role.as_str(), "invitedBy": found.invited_by})
                    .to_string(),
            ),
            request_id,
        },
    )
    .await?;
    Ok(role)
}
