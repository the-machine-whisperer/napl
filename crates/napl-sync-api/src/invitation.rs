use crate::auth::{mint_token, principal_ok, signed_in_still, token_hash, Caller, Role, Session};
use crate::db::{db_err, scoped, set, Db};
use crate::device::{approve_in, know, refuse_code, would_approve, Footing, Typed};
use crate::hold::{self, Access};
use crate::locks;
use crate::server::App;
use crate::tenancy::{allow, member_json, owner, record, record_as, still_owner, Audit};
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

impl Invitation {
    /// What a sign-in made here is worth: no more than its inviter could vouch
    /// for, which is their org. The operator vouches for the whole server.
    fn limit(&self) -> Option<&str> {
        self.invited_by.as_ref().map(|_| self.org.as_str())
    }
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
    /// The org a terminal signed in here reaches, or none for every project of
    /// the principal.
    pub limited_to: Option<String>,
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

/// The open invitation of a link. One for or by a person who is being erased
/// opens nothing.
async fn find(tx: &Transaction<'_>, hash: &str) -> Result<Option<Invitation>, SyncError> {
    set(tx, "app.token_hash", hash).await?;
    let row = tx
        .query_opt(
            "select org, project, principal, role, invited_by from invitations \
             where hash = $1 and expires_at > now() \
             and not exists (select 1 from erasures e where e.principal in (invitations.principal, invitations.invited_by))",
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

/// Whether the link alone signs its name in. The operator's link does unless
/// someone is signed in under the name without a limit. An owner's link brings
/// in new people only: names that never belonged to a project of the owner's
/// org, which also have no sign-in limited to it, since one comes with a
/// membership. It asks about nothing outside that org, so it tells an owner
/// nothing about the rest of the server.
async fn link_suffices(tx: &Transaction<'_>, invitation: &Invitation) -> Result<bool, SyncError> {
    let known = if invitation.invited_by.is_none() {
        tx.query_one(
            "select exists (select 1 from standings s join chains c on c.standing = s.id \
             where s.principal = $1 and s.limited_to is null and c.expires_at > now())",
            &[&invitation.principal],
        )
        .await
    } else {
        tx.query_one(
            "select exists (select 1 from org_people where org = $2 and principal = $1) \
             or exists (select 1 from members where org = $2 and principal = $1)",
            &[&invitation.principal, &invitation.org],
        )
        .await
    };
    let known: bool = known.map_err(db_err)?.get(0);
    Ok(!known)
}

/// Whether a sign-in proves the invited name. It has to reach the org, and a
/// limited one never stands in for the person the operator named.
async fn proves(
    tx: &Transaction<'_>,
    invitation: &Invitation,
    signed_in: Option<&Session>,
) -> Result<bool, SyncError> {
    let Some(session) = signed_in.filter(|session| session.principal == invitation.principal)
    else {
        return Ok(false);
    };
    let reaches = if invitation.invited_by.is_none() {
        session.limited_to.is_none()
    } else {
        session.reaches(&invitation.org)
    };
    Ok(reaches && signed_in_still(tx, session).await?)
}

async fn proof(
    tx: &Transaction<'_>,
    invitation: &Invitation,
    signed_in: Option<&Session>,
) -> Result<Proof, SyncError> {
    if proves(tx, invitation, signed_in).await? {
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
    signed_in: Option<&Session>,
) -> Result<Option<Shown>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let Some(found) = find(&tx, &token_hash(token)).await? else {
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
        limited_to: found.limit().map(str::to_string),
        project: found.project,
        principal: found.principal,
        invited_by: found.invited_by,
    }))
}

/// The answer to somebody who has not shown enough to spend the link.
fn unproven(proof: Proof, terminal: bool) -> Option<Accepted> {
    match proof {
        Proof::SignInFirst => Some(Accepted::SignInFirst),
        Proof::Link if !terminal => Some(Accepted::NoCode),
        Proof::Link | Proof::SignedIn => None,
    }
}

/// Spends the link: approves the code as its principal, makes the principal a
/// member and writes the audit row, or changes nothing but the counts of wrong
/// codes. It looks first and goes into the name only when the link is about to be
/// spent, so no ending waits for links that are only opened. Then it asks again,
/// so whoever ends the name's sign-ins at that moment waits for this one.
pub async fn accept(
    db: &Db,
    token: &str,
    code: &str,
    signed_in: Option<&Session>,
    request_id: &str,
) -> Result<Accepted, SyncError> {
    let hash = token_hash(token);
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let Some(found) = find(&tx, &hash).await? else {
        return Ok(Accepted::Gone);
    };
    set(&tx, "app.org", &found.org).await?;
    locks::project_briefly(&tx, &found.project).await?;
    hold::require(&tx, &found.project, Access::Write).await?;
    let Some(found) = find(&tx, &hash).await? else {
        return Ok(Accepted::Gone);
    };
    if !inviter_still_owns(&tx, &found).await? {
        return Ok(Accepted::Gone);
    }
    let terminal = !code.trim().is_empty();
    let shown = proof(&tx, &found, signed_in).await?;
    if let Some(refused) = unproven(shown, terminal) {
        return Ok(refused);
    }
    let own = signed_in.filter(|session| {
        shown == Proof::SignedIn && session.limited_to.as_deref() == found.limit()
    });
    let typed = Typed {
        code,
        principal: &found.principal,
        limited_to: found.limit(),
        inviter: found.invited_by.as_deref(),
        footing: own.map_or(Footing::New, |session| Footing::Of(&session.chain)),
    };
    if terminal && !would_approve(&tx, &typed).await? {
        let refused = refuse_code(&tx, &typed).await?;
        tx.commit().await.map_err(db_err)?;
        return Ok(Accepted::Code(refused));
    }
    locks::enter(&tx, &found.principal).await?;
    if proof(&tx, &found, signed_in).await? != shown {
        return Ok(Accepted::SignInFirst);
    }
    if terminal {
        if let Err(refused) = approve_in(&tx, &typed).await? {
            tx.commit().await.map_err(db_err)?;
            return Ok(Accepted::Code(refused));
        }
    }
    know(&tx, &found.principal).await?;
    if shown == Proof::Link && !first_of_the_name(&tx, &found).await? {
        return Ok(Accepted::SignInFirst);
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

/// Takes the name for whoever holds this link. Of two people who accept links for
/// one new name at once the later waits here for the other and then has to sign
/// in. The operator's link is not bound to new names.
async fn first_of_the_name(
    tx: &Transaction<'_>,
    invitation: &Invitation,
) -> Result<bool, SyncError> {
    if invitation.invited_by.is_none() {
        return Ok(true);
    }
    let taken = tx
        .execute(
            "insert into org_people (org, principal) values ($1, $2) on conflict do nothing",
            &[&invitation.org, &invitation.principal],
        )
        .await
        .map_err(db_err)?;
    Ok(taken == 1)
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
    record_as(
        tx,
        &found.org,
        &found.principal,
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
