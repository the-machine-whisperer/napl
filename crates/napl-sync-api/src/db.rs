#![cfg(feature = "proto")]

use crate::envelope::Inspected;
use crate::wire::{unavailable, SyncError};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_postgres::{Client, NoTls};

const POOL_SIZE: usize = 24;
const POOL_WAIT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const STATEMENT_TIMEOUT: Duration = Duration::from_millis(2500);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_RETRIES: u32 = 3;
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(5);
const MIGRATE_ATTEMPTS: u32 = 60;
const MIGRATE_LOCK: i64 = 7_351_001;
const TIMESTAMP_FORMAT: &str = r#"YYYY-MM-DD"T"HH24:MI:SS.MS"Z""#;

const SCHEMA: &str = r#"
create table if not exists projects (
    id text primary key,
    org text not null,
    version bigint not null default 0
);
create table if not exists tokens (
    hash text primary key,
    project text not null references projects (id)
);
create table if not exists objects (
    project text not null,
    hash text not null,
    kind text not null,
    size integer not null,
    primary key (project, hash)
);
create table if not exists edges (
    project text not null,
    src text not null,
    dst text not null,
    role text not null,
    promisable boolean not null,
    primary key (project, src, dst, role)
);
create index if not exists edges_by_src on edges (project, src);
create table if not exists closed (
    project text not null,
    hash text not null,
    primary key (project, hash)
);
create table if not exists decisions (
    project text not null,
    hash text not null,
    subject_kind text not null,
    subject_id text not null,
    outcome text not null,
    primary key (project, hash)
);
create index if not exists decisions_by_subject on decisions (project, subject_id);
create table if not exists refs (
    project text not null,
    name text not null,
    value text null,
    version bigint not null default 0,
    updated_by text not null,
    updated_at timestamptz not null default now(),
    primary key (project, name)
);
create table if not exists events (
    project text not null,
    version bigint not null,
    ref text not null,
    before text null,
    after text null,
    reset boolean not null default false,
    at timestamptz not null default now(),
    request_id text null,
    primary key (project, version)
);
create table if not exists move_decisions (
    project text not null,
    version bigint not null,
    decision text not null,
    primary key (project, version, decision)
);
create table if not exists audit (
    seq bigserial primary key,
    v smallint not null default 1,
    at timestamptz not null default now(),
    org text not null,
    project text not null,
    actor text not null,
    action text not null,
    target text not null,
    before text null,
    after text null,
    request_id text not null
);
create index if not exists audit_by_project on audit (project, action);
create or replace function audit_is_insert_only() returns trigger as $$
begin
    raise exception 'the audit log is insert-only';
end;
$$ language plpgsql;
drop trigger if exists audit_no_change on audit;
create trigger audit_no_change before update or delete on audit
    for each row execute function audit_is_insert_only();
drop trigger if exists audit_no_truncate on audit;
create trigger audit_no_truncate before truncate on audit
    for each statement execute function audit_is_insert_only();
"#;

struct PoolInner {
    config: tokio_postgres::Config,
    idle: Mutex<Vec<Client>>,
    permits: Arc<Semaphore>,
}

pub struct Conn {
    client: Option<Client>,
    inner: Arc<PoolInner>,
    _permit: OwnedSemaphorePermit,
}

impl Deref for Conn {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client.as_ref().expect("a checked-out connection holds its client")
    }
}

impl DerefMut for Conn {
    fn deref_mut(&mut self) -> &mut Client {
        self.client.as_mut().expect("a checked-out connection holds its client")
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            if !client.is_closed() {
                if let Ok(mut idle) = self.inner.idle.lock() {
                    idle.push(client);
                }
            }
        }
    }
}

async fn answers(client: &Client) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, client.simple_query("")).await,
        Ok(Ok(_))
    )
}

fn configure(url: &str) -> Result<tokio_postgres::Config, String> {
    let mut config: tokio_postgres::Config = url.parse().map_err(|error| format!("database url: {error}"))?;
    let timeout = format!("-c statement_timeout={}", STATEMENT_TIMEOUT.as_millis());
    let options = match config.get_options() {
        Some(existing) => format!("{existing} {timeout}"),
        None => timeout,
    };
    config
        .options(options)
        .connect_timeout(CONNECT_TIMEOUT)
        .keepalives(true)
        .keepalives_idle(KEEPALIVE_IDLE)
        .keepalives_interval(KEEPALIVE_INTERVAL)
        .keepalives_retries(KEEPALIVE_RETRIES)
        .tcp_user_timeout(TCP_USER_TIMEOUT);
    Ok(config)
}

#[derive(Clone)]
struct Pool {
    inner: Arc<PoolInner>,
}

impl Pool {
    fn new(config: tokio_postgres::Config) -> Pool {
        Pool {
            inner: Arc::new(PoolInner {
                config,
                idle: Mutex::new(Vec::new()),
                permits: Arc::new(Semaphore::new(POOL_SIZE)),
            }),
        }
    }

    fn take_idle(&self) -> Option<Client> {
        let mut idle = self.inner.idle.lock().ok()?;
        while let Some(client) = idle.pop() {
            if !client.is_closed() {
                return Some(client);
            }
        }
        None
    }

    fn discard_idle(&self) {
        if let Ok(mut idle) = self.inner.idle.lock() {
            idle.clear();
        }
    }

    async fn take_live(&self) -> Option<Client> {
        while let Some(client) = self.take_idle() {
            if answers(&client).await {
                return Some(client);
            }
            self.discard_idle();
        }
        None
    }

    async fn get(&self) -> Result<Conn, String> {
        let permit = tokio::time::timeout(POOL_WAIT, self.inner.permits.clone().acquire_owned())
            .await
            .map_err(|_| "no free database connection".to_string())?
            .map_err(|error| error.to_string())?;
        let client = match self.take_live().await {
            Some(client) => client,
            None => self.connect().await?,
        };
        Ok(Conn {
            client: Some(client),
            inner: self.inner.clone(),
            _permit: permit,
        })
    }

    async fn connect(&self) -> Result<Client, String> {
        let attempt = tokio::time::timeout(CONNECT_TIMEOUT, self.inner.config.connect(NoTls));
        let (client, connection) = attempt
            .await
            .map_err(|_| "database connect timed out".to_string())?
            .map_err(|error| error.to_string())?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(client)
    }
}

#[derive(Clone)]
pub struct Db {
    pool: Pool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefState {
    pub value: Option<String>,
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    pub version: i64,
    pub ref_name: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub reset: bool,
    pub at: String,
    pub request_id: Option<String>,
}

pub fn db_err(error: impl std::fmt::Display) -> SyncError {
    eprintln!("database error: {error}");
    unavailable("the database is unavailable")
}

impl Db {
    pub fn connect(url: &str) -> Result<Db, String> {
        Ok(Db {
            pool: Pool::new(configure(url)?),
        })
    }

    pub async fn conn(&self) -> Result<Conn, SyncError> {
        self.pool.get().await.map_err(db_err)
    }

    pub async fn migrate(&self) -> Result<(), String> {
        let mut last = String::new();
        for _ in 0..MIGRATE_ATTEMPTS {
            match self.try_migrate().await {
                Ok(()) => return Ok(()),
                Err(error) => last = error,
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(format!("schema: {last}"))
    }

    async fn try_migrate(&self) -> Result<(), String> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await.map_err(|error| error.to_string())?;
        tx.execute("select pg_advisory_xact_lock($1)", &[&MIGRATE_LOCK])
            .await
            .map_err(|error| error.to_string())?;
        tx.batch_execute(SCHEMA).await.map_err(|error| error.to_string())?;
        tx.commit().await.map_err(|error| error.to_string())
    }

    pub async fn ensure_project(&self, project: &str, org: &str) -> Result<String, SyncError> {
        let conn = self.conn().await?;
        conn.execute(
            "insert into projects (id, org) values ($1, $2) on conflict (id) do nothing",
            &[&project, &org],
        )
        .await
        .map_err(db_err)?;
        let row = conn
            .query_one("select org from projects where id = $1", &[&project])
            .await
            .map_err(db_err)?;
        Ok(row.get(0))
    }

    pub async fn project_of_token(&self, token_hash: &str) -> Result<Option<(String, String)>, SyncError> {
        let conn = self.conn().await?;
        let row = conn
            .query_opt(
                "select t.project, p.org from tokens t join projects p on p.id = t.project where t.hash = $1",
                &[&token_hash],
            )
            .await
            .map_err(db_err)?;
        Ok(row.map(|row| (row.get(0), row.get(1))))
    }

    pub async fn provision(&self, project: &str, org: &str, token_hash: &str) -> Result<(), SyncError> {
        self.ensure_project(project, org).await?;
        let conn = self.conn().await?;
        conn.execute(
            "insert into tokens (hash, project) values ($1, $2) on conflict (hash) do nothing",
            &[&token_hash, &project],
        )
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn missing(&self, project: &str, names: &[String]) -> Result<Vec<String>, SyncError> {
        let conn = self.conn().await?;
        let rows = conn
            .query(
                "select hash from objects where project = $1 and hash = any($2)",
                &[&project, &names],
            )
            .await
            .map_err(db_err)?;
        let stored: std::collections::HashSet<String> = rows.iter().map(|row| row.get(0)).collect();
        Ok(names.iter().filter(|name| !stored.contains(*name)).cloned().collect())
    }

    pub async fn has_object(&self, project: &str, name: &str) -> Result<bool, SyncError> {
        let conn = self.conn().await?;
        let row = conn
            .query_opt(
                "select 1 from objects where project = $1 and hash = $2",
                &[&project, &name],
            )
            .await
            .map_err(db_err)?;
        Ok(row.is_some())
    }

    pub async fn is_approved_proposal(&self, project: &str, hash: &str) -> Result<bool, SyncError> {
        let conn = self.conn().await?;
        let row = conn
            .query_opt(
                "select 1 from decisions where project = $1 and subject_kind = 'proposal' \
                 and outcome = 'approved' and subject_id = $2 limit 1",
                &[&project, &hash],
            )
            .await
            .map_err(db_err)?;
        Ok(row.is_some())
    }

    pub async fn index_object(
        &self,
        project: &str,
        name: &str,
        inspected: &Inspected,
        size: usize,
    ) -> Result<bool, SyncError> {
        let mut conn = self.conn().await?;
        let tx = conn.transaction().await.map_err(db_err)?;
        let size = i32::try_from(size).unwrap_or(i32::MAX);
        let created = tx
            .execute(
                "insert into objects (project, hash, kind, size) values ($1, $2, $3, $4) on conflict do nothing",
                &[&project, &name, &inspected.kind.as_wire(), &size],
            )
            .await
            .map_err(db_err)?
            == 1;
        for edge in &inspected.edges {
            tx.execute(
                "insert into edges (project, src, dst, role, promisable) values ($1, $2, $3, $4, $5) \
                 on conflict do nothing",
                &[&project, &name, &edge.dst, &edge.role, &edge.promisable],
            )
            .await
            .map_err(db_err)?;
        }
        if let Some(decision) = &inspected.decision {
            tx.execute(
                "insert into decisions (project, hash, subject_kind, subject_id, outcome) \
                 values ($1, $2, $3, $4, $5) on conflict do nothing",
                &[
                    &project,
                    &name,
                    &decision.subject_kind,
                    &decision.subject_id,
                    &decision.outcome,
                ],
            )
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(created)
    }

    pub async fn record_ingress(
        &self,
        project: &str,
        org: &str,
        reason: &str,
        names: &[String],
        request_id: &str,
    ) -> Result<(), SyncError> {
        let conn = self.conn().await?;
        let target = format!("{reason}:{}", names.first().map(String::as_str).unwrap_or(""));
        conn.execute(
            "insert into audit (org, project, actor, action, target, request_id) \
             values ($1, $2, 'server', 'ingress.refused', $3, $4)",
            &[&org, &project, &target, &request_id],
        )
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_ref(&self, project: &str, name: &str) -> Result<RefState, SyncError> {
        let conn = self.conn().await?;
        let row = conn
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

    pub async fn list_refs(&self, project: &str) -> Result<(Vec<(String, String, i64)>, i64), SyncError> {
        let mut conn = self.conn().await?;
        let tx = conn
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(db_err)?;
        let rows = tx
            .query(
                "select name, value, version from refs where project = $1 and value is not null order by name",
                &[&project],
            )
            .await
            .map_err(db_err)?;
        let counter = tx
            .query_opt("select version from projects where id = $1", &[&project])
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        let refs = rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        Ok((refs, counter.map(|row| row.get(0)).unwrap_or(0)))
    }

    pub async fn events(&self, project: &str, after: i64, limit: i64) -> Result<(Vec<EventRow>, bool), SyncError> {
        let conn = self.conn().await?;
        let sql = format!(
            "select version, ref, before, after, reset, to_char(at at time zone 'utc', '{TIMESTAMP_FORMAT}'), request_id \
             from events where project = $1 and version > $2 order by version limit $3"
        );
        let rows = conn.query(&sql, &[&project, &after, &(limit + 1)]).await.map_err(db_err)?;
        let more = rows.len() as i64 > limit;
        let events = rows
            .iter()
            .take(limit as usize)
            .map(|row| EventRow {
                version: row.get(0),
                ref_name: row.get(1),
                before: row.get(2),
                after: row.get(3),
                reset: row.get(4),
                at: row.get(5),
                request_id: row.get(6),
            })
            .collect();
        Ok((events, more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_connection_carries_the_statement_timeout_and_the_keepalive_settings() {
        let config = configure("postgres://u:p@127.0.0.1:5432/d").expect("a valid url");
        let expected = format!("-c statement_timeout={}", STATEMENT_TIMEOUT.as_millis());
        assert_eq!(config.get_options(), Some(expected.as_str()));
        assert!(config.get_keepalives());
        assert_eq!(config.get_keepalives_idle(), KEEPALIVE_IDLE);
        assert_eq!(config.get_keepalives_interval(), Some(KEEPALIVE_INTERVAL));
        assert_eq!(config.get_keepalives_retries(), Some(KEEPALIVE_RETRIES));
        assert_eq!(config.get_tcp_user_timeout(), Some(&TCP_USER_TIMEOUT));
        assert_eq!(config.get_connect_timeout(), Some(&CONNECT_TIMEOUT));
    }

    #[test]
    fn an_options_parameter_in_the_url_is_kept_and_cannot_loosen_the_statement_timeout() {
        let config =
            configure("postgres://u:p@127.0.0.1:5432/d?options=-c%20statement_timeout%3D600000").expect("a valid url");
        let expected = format!("-c statement_timeout=600000 -c statement_timeout={}", STATEMENT_TIMEOUT.as_millis());
        assert_eq!(config.get_options(), Some(expected.as_str()));
    }
}
