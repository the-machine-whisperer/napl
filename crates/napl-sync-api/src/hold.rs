use crate::db::{db_err, scoped, Db};
use crate::wire::{frozen, project_absent, quota_exceeded, suspended, SyncError};
use tokio_postgres::Transaction;

pub const DEFAULT_QUOTA_BYTES: i64 = 5 * 1024 * 1024 * 1024;

/// What a route does to a project, which decides how it answers while the
/// operator holds that project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Goes on in every state: probes, sign-in, sign-out and revocation.
    Open,
    /// Refused while the project is suspended: reading, and cutting someone off.
    Read,
    /// Refused while the project is frozen or suspended.
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
    pub frozen: bool,
    pub suspended: bool,
    pub used_bytes: i64,
    pub quota_bytes: Option<i64>,
}

impl Hold {
    pub fn allow(&self, access: Access) -> Result<(), SyncError> {
        match access {
            Access::Open => Ok(()),
            _ if self.suspended => Err(suspended()),
            Access::Write if self.frozen => Err(frozen()),
            Access::Read | Access::Write => Ok(()),
        }
    }

    pub fn room_for(&self, size: usize, default: i64) -> Result<(), SyncError> {
        let limit = self.quota_bytes.unwrap_or(default);
        let added = i64::try_from(size).unwrap_or(i64::MAX);
        if self.used_bytes.saturating_add(added) > limit {
            Err(quota_exceeded(self.used_bytes, limit, size))
        } else {
            Ok(())
        }
    }
}

pub async fn read(tx: &Transaction<'_>, project: &str) -> Result<Hold, SyncError> {
    let row = tx
        .query_opt(
            "select p.frozen, p.suspended, u.used_bytes, u.quota_bytes from projects p \
             join project_usage u on u.project = p.id where p.id = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?
        .ok_or_else(project_absent)?;
    Ok(Hold {
        frozen: row.get(0),
        suspended: row.get(1),
        used_bytes: row.get(2),
        quota_bytes: row.get(3),
    })
}

pub async fn require(
    tx: &Transaction<'_>,
    project: &str,
    access: Access,
) -> Result<Hold, SyncError> {
    let hold = read(tx, project).await?;
    hold.allow(access)?;
    Ok(hold)
}

/// Read from the database on every call, so a switch by the operator holds on
/// the next request of every running instance.
pub async fn gate(db: &Db, org: &str, project: &str, access: Access) -> Result<(), SyncError> {
    if access == Access::Open {
        return Ok(());
    }
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, org).await?;
    require(&tx, project, access).await?;
    tx.commit().await.map_err(db_err)
}
