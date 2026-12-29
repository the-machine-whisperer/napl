use crate::auth::{mint_token, principal_ok, project_name_ok, token_hash, Role};
use crate::db::{db_err, Db};
use crate::steps::{Operator, Stop, Try, OPERATOR, PROJECT_ROW};
use crate::wire::{usage, SyncError};
use tokio_postgres::Transaction;

/// Takes the project and the name of its owner for this transaction.
async fn locked_for_provision(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    owner: Option<&str>,
) -> Result<(), Stop> {
    let trying = Try::new(tx);
    let the_project = format!("the project {project}");
    let new_org = "insert into orgs (org) values ($1) on conflict do nothing";
    let new_project = "insert into projects (id, org) values ($1, $2) on conflict (id) do nothing";
    let new_name = "insert into principals (id) values ($1) on conflict do nothing";
    trying
        .run(&format!("the org {org}"), new_org, &[&org])
        .await?;
    trying
        .run(&the_project, new_project, &[&project, &org])
        .await?;
    if let Some(owner) = owner {
        let the_name = format!("the name {owner}");
        trying.run(&the_project, PROJECT_ROW, &[&project]).await?;
        if !trying.name(owner).await? {
            trying.run(&the_name, new_name, &[&owner]).await?;
        }
    }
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
    let holder: String = tx
        .query_one("select org from projects where id = $1", &[&project])
        .await
        .map_err(db_err)?
        .get(0);
    if holder != org {
        return Err(usage(format!("project {project} belongs to another org")));
    }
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

/// Tries until every lock was free and the time of a try was enough.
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
    Operator::new(db)
        .await?
        .step(async |tx: &Transaction<'_>| {
            if !provisioned_already(tx, &token).await? {
                locked_for_provision(tx, org, project, owner).await?;
                provision_in(tx, org, project, owner, &token, invitation).await?;
            }
            Ok(())
        })
        .await
        .map_err(|stop| stop.after_all_tries("provision", "changed nothing"))?;
    Ok(token)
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
                "update projects set frozen = $1 where ($2::text is null or id = $2) and frozen <> $1 returning id, org"
            }
            Switch::Suspend | Switch::Resume => {
                "update projects set suspended = $1 where ($2::text is null or id = $2) and suspended <> $1 returning id, org"
            }
        }
    }

    fn on(self) -> bool {
        matches!(self, Switch::Freeze | Switch::Suspend)
    }
}

async fn known(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    tx.query_opt("select 1 from projects where id = $1", &[&project])
        .await
        .map_err(db_err)?
        .map(|_| ())
        .ok_or_else(|| usage(format!("there is no project {project}")))
}

/// Holds or releases one project, or every one with no name, and returns how
/// many changed. Freezing all also freezes the projects provisioned later.
pub async fn switch(db: &Db, switch: Switch, project: Option<&str>) -> Result<usize, SyncError> {
    if project.is_none() && matches!(switch, Switch::Suspend | Switch::Resume) {
        return Err(usage("suspend and resume take one project"));
    }
    let mut client = db.admin().await.map_err(db_err)?;
    let tx = client.transaction().await.map_err(db_err)?;
    match project {
        Some(project) => known(&tx, project).await?,
        None => {
            tx.execute("update service_freeze set frozen = $1", &[&switch.on()])
                .await
                .map_err(db_err)?;
        }
    }
    tx.execute(
        "select 1 from projects where $1::text is null or id = $1 order by id for update",
        &[&project],
    )
    .await
    .map_err(db_err)?;
    let changed = tx
        .query(switch.update(), &[&switch.on(), &project])
        .await
        .map_err(db_err)?;
    for row in &changed {
        let (project, org): (String, String) = (row.get(0), row.get(1));
        tx.execute(
            "insert into audit (org, project, actor, action, target, request_id) \
             values ($1, $2, $3, $4, 'project', 'operator')",
            &[&org, &project, &OPERATOR, &switch.action()],
        )
        .await
        .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(changed.len())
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
