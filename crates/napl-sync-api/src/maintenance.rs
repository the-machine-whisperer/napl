use crate::auth::{mint_token, principal_ok, project_name_ok, token_hash, Role};
use crate::db::{db_err, Db};
use crate::locks::{self, Space};
use crate::steps::{Operator, Stop, Try, OPERATOR, PROJECT_ROW};
use crate::wire::{usage, SyncError};
use tokio_postgres::{Client, Transaction};

async fn org_of(tx: &Transaction<'_>, project: &str) -> Result<Option<String>, SyncError> {
    let row = tx
        .query_opt("select org from projects where id = $1", &[&project])
        .await
        .map_err(db_err)?;
    Ok(row.map(|row| row.get(0)))
}

fn belongs(holder: Option<String>, org: &str, project: &str) -> Result<(), SyncError> {
    match holder {
        Some(holder) if holder != org => {
            Err(usage(format!("project {project} belongs to another org")))
        }
        _ => Ok(()),
    }
}

/// Ends what stands on the name in the org before the name becomes owner, and
/// makes the name known there, so that no owner's link signs it in by itself any
/// more.
async fn end_claims(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    owner: &str,
) -> Result<(), Stop> {
    locks::limit(tx).await?;
    belongs(org_of(tx, project).await?, org, project)?;
    crate::erasure::none_open(tx, owner).await?;
    crate::device::end_sign_ins(tx, owner, org).await?;
    crate::device::know(tx, owner).await?;
    tx.execute(
        "insert into org_people (org, principal) values ($1, $2) on conflict do nothing",
        &[&org, &owner],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Takes the project for this transaction, past the door, since naming an owner
/// ends what somebody else made of the name.
async fn locked_for_provision(tx: &Transaction<'_>, org: &str, project: &str) -> Result<(), Stop> {
    let trying = Try::new(tx);
    let new_org = "insert into orgs (org) values ($1) on conflict do nothing";
    let new_project = "insert into projects (id, org) values ($1, $2) on conflict (id) do nothing";
    trying
        .run(&format!("the org {org}"), new_org, &[&org])
        .await?;
    trying
        .run(
            &format!("the project {project}"),
            new_project,
            &[&project, &org],
        )
        .await?;
    trying.project_to_end(project).await?;
    trying.ready().await?;
    Ok(())
}

/// The caller holds what `locked_for_provision` takes.
async fn provision_in(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    owner: Option<&str>,
    token: &str,
    invitation: Option<&str>,
) -> Result<(), SyncError> {
    belongs(org_of(tx, project).await?, org, project)?;
    if let Some(owner) = owner {
        crate::device::end_sign_ins(tx, owner, org).await?;
        tx.execute(
            "insert into members (org, project, principal, role) values ($1, $2, $3, $4) \
             on conflict (project, principal) do update set role = excluded.role",
            &[&org, &project, &owner, &Role::Owner.as_str()],
        )
        .await
        .map_err(db_err)?;
        let after = serde_json::json!({"principal": owner, "role": "owner"}).to_string();
        tx.execute(
            "insert into audit (org, project, actor, action, target, after, request_id) \
             values ($1, $2, $3, 'member.add', 'member', $4, 'operator')",
            &[&org, &project, &OPERATOR, &after],
        )
        .await
        .map_err(db_err)?;
        if let Some(invitation) = invitation {
            crate::invitation::put(tx, org, project, owner, Role::Owner, None, invitation).await?;
            tx.execute(
                "insert into audit (org, project, actor, action, target, after, request_id) \
                 values ($1, $2, $3, 'member.invite', 'member', $4, 'operator')",
                &[&org, &project, &OPERATOR, &after],
            )
            .await
            .map_err(db_err)?;
        }
    }
    let root = format!("{OPERATOR}:{project}");
    let standing = crate::tenancy::stand_grants(tx, org, project, &root).await?;
    tx.execute(
        "insert into grants (hash, org, project, role, created_by, root, standing) \
         values ($1, $2, $3, $4, $5, $6, $7)",
        &[
            &token_hash(token),
            &org,
            &project,
            &Role::Owner.as_str(),
            &OPERATOR,
            &root,
            &standing,
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub async fn provision(
    db: &Db,
    org: &str,
    project: &str,
    owner: Option<&str>,
) -> Result<String, SyncError> {
    provisioned(db, org, project, owner, None).await
}

/// Provisions a project and its owner's invitation, so that the first sign-in
/// needs no further operator command. Returns the owner grant and the link's
/// token.
pub async fn provision_inviting(
    db: &Db,
    org: &str,
    project: &str,
    owner: &str,
) -> Result<(String, String), SyncError> {
    let invitation = mint_token()?;
    let token = provisioned(db, org, project, Some(owner), Some(&invitation)).await?;
    Ok((token, invitation))
}

/// Whether an earlier try was committed although its answer was lost.
async fn provisioned_already(tx: &Transaction<'_>, token: &str) -> Result<bool, SyncError> {
    let made = tx
        .query_opt(
            "select 1 from grants where hash = $1",
            &[&token_hash(token)],
        )
        .await
        .map_err(db_err)?;
    Ok(made.is_some())
}

/// Ends the claims to the owner's name first and waits for what they had in
/// flight. Then one transaction ends what a link accepted in between made and
/// makes the name owner, so whoever claimed it is never signed in while it is
/// one. Each step is tried until every lock was free and its time was enough.
async fn provisioned(
    db: &Db,
    org: &str,
    project: &str,
    owner: Option<&str>,
    invitation: Option<&str>,
) -> Result<String, SyncError> {
    if !project_name_ok(project) || !project_name_ok(org) {
        return Err(usage(
            "an org and a project are 1 to 128 letters, digits and . _ -",
        ));
    }
    if owner.is_some_and(|owner| !principal_ok(owner)) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let token = mint_token()?;
    let mut admin = Operator::new(db).await?;
    if let Some(owner) = owner {
        admin
            .step(async |tx: &Transaction<'_>| end_claims(tx, org, project, owner).await)
            .await
            .map_err(|stop| stop.after_all_tries("provision", "changed nothing"))?;
    }
    let done = match owner {
        Some(_) => "ended the sign-ins to that name in the org and nothing else, run it again",
        None => "changed nothing",
    };
    settled(&mut admin, owner, done).await?;
    admin
        .step(async |tx: &Transaction<'_>| {
            if !provisioned_already(tx, &token).await? {
                locked_for_provision(tx, org, project).await?;
                provision_in(tx, org, project, owner, &token, invitation).await?;
            }
            Ok(())
        })
        .await
        .map_err(|stop| stop.after_all_tries("provision", done))?;
    let done = "is not sure that what was sent under that name before is over, run it again";
    settled(&mut admin, owner, done).await?;
    Ok(token)
}

async fn settled(
    admin: &mut Operator<'_>,
    owner: Option<&str>,
    done: &str,
) -> Result<(), SyncError> {
    match owner {
        Some(owner) => admin
            .settled(owner)
            .await
            .map_err(|stop| stop.after_all_tries("provision", done)),
        None => Ok(()),
    }
}

/// A switch the operator throws on a project, or on all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Freeze,
    Thaw,
    Suspend,
    Resume,
}

impl Switch {
    fn action(self) -> &'static str {
        match self {
            Switch::Freeze => "project.freeze",
            Switch::Thaw => "project.thaw",
            Switch::Suspend => "project.suspend",
            Switch::Resume => "project.resume",
        }
    }

    fn update(self) -> &'static str {
        match self {
            Switch::Freeze | Switch::Thaw => {
                "update projects set frozen = $1 where id = $2 and frozen <> $1 returning org"
            }
            Switch::Suspend | Switch::Resume => {
                "update projects set suspended = $1 where id = $2 and suspended <> $1 returning org"
            }
        }
    }

    fn on(self) -> bool {
        matches!(self, Switch::Freeze | Switch::Suspend)
    }
}

/// Throws the switch on one project and says whether that changed it.
async fn switch_one(client: &mut Client, switch: Switch, project: &str) -> Result<bool, SyncError> {
    let tx = client.transaction().await.map_err(db_err)?;
    locks::own(&tx, Space::Projects, project).await?;
    tx.query_opt(PROJECT_ROW, &[&project])
        .await
        .map_err(db_err)?
        .ok_or_else(|| usage(format!("there is no project {project}")))?;
    let changed = tx
        .query_opt(switch.update(), &[&switch.on(), &project])
        .await
        .map_err(db_err)?;
    if let Some(row) = &changed {
        let org: String = row.get(0);
        tx.execute(
            "insert into audit (org, project, actor, action, target, request_id) \
             values ($1, $2, $3, $4, 'project', 'operator')",
            &[&org, &project, &OPERATOR, &switch.action()],
        )
        .await
        .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(changed.is_some())
}

/// Holds or releases one project, or every one with no name, and returns how
/// many changed. Freezing all also freezes the projects provisioned later. Each
/// project is held by itself, so nobody waits for one while another is busy.
pub async fn switch(db: &Db, switch: Switch, project: Option<&str>) -> Result<usize, SyncError> {
    if project.is_none() && matches!(switch, Switch::Suspend | Switch::Resume) {
        return Err(usage("suspend and resume take one project"));
    }
    let mut client = db.admin().await.map_err(db_err)?;
    let projects: Vec<String> = match project {
        Some(project) => vec![project.to_string()],
        None => {
            client
                .execute("update service_freeze set frozen = $1", &[&switch.on()])
                .await
                .map_err(db_err)?;
            client
                .query("select id from projects order by id", &[])
                .await
                .map_err(db_err)?
                .iter()
                .map(|row| row.get(0))
                .collect()
        }
    };
    let mut changed = 0;
    for project in &projects {
        changed += usize::from(switch_one(&mut client, switch, project).await?);
    }
    Ok(changed)
}

/// Sets the object bytes one project may hold and returns the bytes it holds.
pub async fn set_quota(db: &Db, project: &str, bytes: i64) -> Result<i64, SyncError> {
    if bytes < 0 {
        return Err(usage("a quota is a number of bytes, 0 or more"));
    }
    let mut client = db.admin().await.map_err(db_err)?;
    let tx = client.transaction().await.map_err(db_err)?;
    let row = tx
        .query_opt(
            "select org, quota_bytes, used_bytes from project_usage where project = $1 for update",
            &[&project],
        )
        .await
        .map_err(db_err)?
        .ok_or_else(|| usage(format!("there is no project {project}")))?;
    let (org, before, used): (String, Option<i64>, i64) = (row.get(0), row.get(1), row.get(2));
    if before != Some(bytes) {
        tx.execute(
            "update project_usage set quota_bytes = $2 where project = $1",
            &[&project, &bytes],
        )
        .await
        .map_err(db_err)?;
        tx.execute(
            "insert into audit (org, project, actor, action, target, before, after, request_id) \
             values ($1, $2, $3, 'quota.set', 'project', $4, $5, 'operator')",
            &[
                &org,
                &project,
                &OPERATOR,
                &before.map(|bytes| bytes.to_string()),
                &bytes.to_string(),
            ],
        )
        .await
        .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(used)
}
