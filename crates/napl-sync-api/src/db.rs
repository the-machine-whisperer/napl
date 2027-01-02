use crate::transport::Transport;
use crate::wire::{unavailable, SyncError};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_postgres::Client;
use tokio_postgres::Transaction;

/// What one server opens at most: connections for everybody, for endings, and the
/// one that finds out who asks for an ending.
const POOL_SIZE: usize = 24;
const ENDINGS_SIZE: usize = 12;
const ASKING_SIZE: usize = 1;
const POOL_WAIT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// What a connection has that nobody waits for: of a start, of `migrate` and of
/// an operator's command.
const UNATTENDED_LIMIT: Duration = Duration::from_secs(30);
pub const STATEMENT_TIMEOUT: Duration = Duration::from_millis(2500);
/// A database that runs has ended a statement by then, one way or the other.
pub(crate) const SILENT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const QUIET_TIMEOUT: Duration = Duration::from_secs(3);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_RETRIES: u32 = 3;
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(5);
const OLDEST_SERVER: i32 = 170_000;
const MIGRATE_PAUSE: Duration = Duration::from_millis(500);
const MIGRATE_LOCK: i64 = 7_351_001;
pub const FALLBACK_SERVICE_ROLE: &str = "napl_sync_service";
const ADMIN_STATEMENT_TIMEOUT: &str = "0";
const MIGRATIONS: [(i32, &str); 8] = [
    (1, include_str!("../migrations/0001_schema.sql")),
    (2, include_str!("../migrations/0002_row_level_security.sql")),
    (3, include_str!("../migrations/0003_landings.sql")),
    (4, include_str!("../migrations/0004_records.sql")),
    (5, include_str!("../migrations/0005_web.sql")),
    (6, include_str!("../migrations/0006_hosted_controls.sql")),
    (7, include_str!("../migrations/0007_limited_sign_ins.sql")),
    (8, include_str!("../migrations/0008_owed_previews.sql")),
];

/// A client and the task that speaks for it. Dropped, the socket closes at once,
/// whatever the database still has to answer.
struct Link {
    client: Client,
    speaking: JoinHandle<()>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.speaking.abort();
    }
}

struct PoolInner {
    config: tokio_postgres::Config,
    transport: Transport,
    size: usize,
    idle: Mutex<Vec<Link>>,
    permits: Arc<Semaphore>,
}

pub struct Conn {
    link: Option<Link>,
    inner: Arc<PoolInner>,
    permit: Option<OwnedSemaphorePermit>,
    runtime: Handle,
}

impl Deref for Conn {
    type Target = Client;

    fn deref(&self) -> &Client {
        &self
            .link
            .as_ref()
            .expect("a checked-out connection holds its client")
            .client
    }
}

impl DerefMut for Conn {
    fn deref_mut(&mut self) -> &mut Client {
        &mut self
            .link
            .as_mut()
            .expect("a checked-out connection holds its client")
            .client
    }
}

impl Conn {
    /// Closes the connection without a word, and lets another be opened for it.
    pub(crate) fn close(mut self) {
        self.link.take();
    }
}

/// A request may end while the database still works on what it sent. The
/// connection counts as taken until that is over, so a crowd that hangs up never
/// makes more connections than the pool has.
impl Drop for Conn {
    fn drop(&mut self) {
        let Some(link) = self.link.take() else {
            return;
        };
        let (inner, permit) = (self.inner.clone(), self.permit.take());
        self.runtime.spawn(async move {
            let quiet = tokio::time::timeout(QUIET_TIMEOUT, link.client.simple_query("")).await;
            if matches!(quiet, Ok(Ok(_))) {
                if let Ok(mut idle) = inner.idle.lock() {
                    idle.push(link);
                }
            }
            drop(permit);
        });
    }
}

/// Whether a pooled connection still answers, or nothing when it says nothing.
async fn answers(client: &Client) -> Option<bool> {
    tokio::time::timeout(PROBE_TIMEOUT, client.simple_query(""))
        .await
        .ok()
        .map(|reply| reply.is_ok())
}

/// Compiling a statement can take longer than a transaction may, so the
/// database does not.
fn session_options() -> String {
    format!(
        "-c jit=off -c statement_timeout={}",
        STATEMENT_TIMEOUT.as_millis()
    )
}

fn configure(
    url: &str,
    role: Option<&str>,
    transport: &Transport,
) -> Result<tokio_postgres::Config, String> {
    let mut config: tokio_postgres::Config = url
        .parse()
        .map_err(|error| format!("database url: {error}"))?;
    let mut timeout = session_options();
    if let Some(role) = role {
        timeout = format!("{timeout} -c role={role}");
    }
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
    transport.secure_database(&mut config)?;
    Ok(config)
}

fn admin_config(url: &str, transport: &Transport) -> Result<tokio_postgres::Config, String> {
    let mut config: tokio_postgres::Config = url
        .parse()
        .map_err(|error| format!("admin database url: {error}"))?;
    let existing = config.get_options().unwrap_or("").to_string();
    config
        .options(format!("{existing} -c statement_timeout={ADMIN_STATEMENT_TIMEOUT}").trim_start());
    transport.secure_database(&mut config)?;
    Ok(config)
}

fn not_taken(limit: Duration) -> String {
    if limit > CONNECT_TIMEOUT {
        format!(
            "the database took no connection within {} seconds",
            UNATTENDED_LIMIT.as_secs()
        )
    } else {
        "database connect timed out".to_string()
    }
}

/// A new connection within `limit`, which the socket has too.
async fn open(
    config: &tokio_postgres::Config,
    transport: &Transport,
    limit: Duration,
) -> Result<(Client, JoinHandle<()>), String> {
    let mut config = config.clone();
    config.connect_timeout(limit);
    let attempt = tokio::time::timeout(limit, config.connect(transport.clone()));
    let (client, connection) = attempt
        .await
        .map_err(|_| not_taken(limit))?
        .map_err(|error| error.to_string())?;
    let speaking = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((client, speaking))
}

#[derive(Clone)]
struct Pool {
    inner: Arc<PoolInner>,
}

impl Pool {
    fn new(config: tokio_postgres::Config, transport: Transport, size: usize) -> Pool {
        Pool {
            inner: Arc::new(PoolInner {
                config,
                transport,
                size,
                idle: Mutex::new(Vec::new()),
                permits: Arc::new(Semaphore::new(size)),
            }),
        }
    }

    fn take_idle(&self) -> Option<Link> {
        let mut idle = self.inner.idle.lock().ok()?;
        while let Some(link) = idle.pop() {
            if !link.client.is_closed() {
                return Some(link);
            }
        }
        None
    }

    fn discard_idle(&self) {
        if let Ok(mut idle) = self.inner.idle.lock() {
            idle.clear();
        }
    }

    async fn take_live(&self) -> Option<Link> {
        while let Some(link) = self.take_idle() {
            match answers(&link.client).await {
                Some(true) => return Some(link),
                Some(false) => {}
                None => self.discard_idle(),
            }
        }
        None
    }

    /// A connection that is idle, or a new one within `limit`.
    async fn get(&self, limit: Duration) -> Result<Conn, String> {
        let permit = tokio::time::timeout(POOL_WAIT, self.inner.permits.clone().acquire_owned())
            .await
            .map_err(|_| "no free database connection".to_string())?
            .map_err(|error| error.to_string())?;
        let link = match self.take_live().await {
            Some(link) => link,
            None => {
                let (client, speaking) =
                    open(&self.inner.config, &self.inner.transport, limit).await?;
                Link { client, speaking }
            }
        };
        Ok(Conn {
            link: Some(link),
            inner: self.inner.clone(),
            permit: Some(permit),
            runtime: Handle::current(),
        })
    }

    /// Opens every connection the pool may have, side by side.
    async fn fill(&self) -> Result<(), String> {
        let mut opening = JoinSet::new();
        for _ in 0..self.inner.size {
            let pool = self.clone();
            opening.spawn(async move { pool.get(UNATTENDED_LIMIT).await });
        }
        let mut opened = Vec::new();
        while let Some(done) = opening.join_next().await {
            opened.push(done.map_err(|error| error.to_string())??);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Db {
    pool: Pool,
    endings: Pool,
    asking: Pool,
    admin: tokio_postgres::Config,
    service_user: Option<(String, String)>,
    connect_limit: Duration,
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

/// The answer when the database took a statement and says nothing more.
pub(crate) fn silent() -> SyncError {
    db_err("the database does not answer")
}

pub async fn set(tx: &Transaction<'_>, setting: &str, value: &str) -> Result<(), SyncError> {
    tx.execute("select set_config($1, $2, true)", &[&setting, &value])
        .await
        .map_err(db_err)?;
    Ok(())
}

pub async fn scoped<'a>(conn: &'a mut Conn, org: &str) -> Result<Transaction<'a>, SyncError> {
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    set(&tx, "app.org", org).await?;
    Ok(tx)
}

fn role_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !name.starts_with(|first: char| first.is_ascii_digit())
}

impl Db {
    pub fn connect(
        url: &str,
        admin_url: Option<&str>,
        transport: &Transport,
    ) -> Result<Db, String> {
        let (role, service_user, admin) = match admin_url {
            Some(admin_url) => {
                let parsed: tokio_postgres::Config = url
                    .parse()
                    .map_err(|error| format!("database url: {error}"))?;
                let user = parsed
                    .get_user()
                    .ok_or("the database url names no user")?
                    .to_string();
                let password = parsed
                    .get_password()
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                    .unwrap_or_default();
                if !role_name_ok(&user) {
                    return Err(format!(
                        "the service role name `{user}` must be letters, digits and _"
                    ));
                }
                (
                    None,
                    Some((user, password)),
                    admin_config(admin_url, transport)?,
                )
            }
            None => (
                Some(FALLBACK_SERVICE_ROLE),
                None,
                admin_config(url, transport)?,
            ),
        };
        Ok(Db::over(
            configure(url, role, transport)?,
            transport,
            admin,
            service_user,
        ))
    }

    fn over(
        config: tokio_postgres::Config,
        transport: &Transport,
        admin: tokio_postgres::Config,
        service_user: Option<(String, String)>,
    ) -> Db {
        let pool = |size| Pool::new(config.clone(), transport.clone(), size);
        Db {
            pool: pool(POOL_SIZE),
            endings: pool(ENDINGS_SIZE),
            asking: pool(ASKING_SIZE),
            admin,
            service_user,
            connect_limit: CONNECT_TIMEOUT,
        }
    }

    /// The same database for whoever nobody waits for: a new connection has
    /// longer.
    pub fn unattended(&self) -> Db {
        Db {
            connect_limit: UNATTENDED_LIMIT,
            ..self.clone()
        }
    }

    pub fn connect_migrated(url: &str, transport: &Transport) -> Result<Db, String> {
        Ok(Db::over(
            configure(url, None, transport)?,
            transport,
            admin_config(url, transport)?,
            None,
        ))
    }

    /// The same database over the connections of endings, which nothing else
    /// takes.
    pub(crate) fn for_endings(&self) -> Db {
        self.over_only(&self.endings)
    }

    /// The same over the one connection that finds out who asks for an ending.
    pub(crate) fn for_asking(&self) -> Db {
        self.over_only(&self.asking)
    }

    fn over_only(&self, pool: &Pool) -> Db {
        Db {
            pool: pool.clone(),
            ..self.clone()
        }
    }

    /// Opens every connection that is kept for endings. A connection belongs to
    /// the threads it was opened on.
    pub(crate) async fn ready_for_endings(&self) -> Result<(), String> {
        self.endings.fill().await?;
        self.asking.fill().await
    }

    pub async fn check_migrated(&self) -> Result<(), String> {
        let latest = MIGRATIONS
            .iter()
            .map(|(version, _)| *version)
            .max()
            .unwrap_or(0);
        let conn = self.pool.get(UNATTENDED_LIMIT).await?;
        let applied: Option<i32> = conn
            .query_one("select max(version) from schema_migrations", &[])
            .await
            .map_err(|error| format!("schema: {error}"))?
            .get(0);
        drop(conn);
        if applied != Some(latest) {
            return Err(format!(
                "the schema is at {applied:?}, run napl-sync-api migrate to reach {latest}"
            ));
        }
        self.unattended().verify_service_role().await
    }

    pub async fn conn(&self) -> Result<Conn, SyncError> {
        self.pool.get(self.connect_limit).await.map_err(db_err)
    }

    pub async fn admin(&self) -> Result<Client, String> {
        self.admin_within(UNATTENDED_LIMIT).await
    }

    async fn admin_within(&self, limit: Duration) -> Result<Client, String> {
        let (client, _) = open(&self.admin, &self.pool.inner.transport, limit).await?;
        Ok(client)
    }

    pub async fn migrate(&self) -> Result<(), String> {
        let started = Instant::now();
        let mut left = UNATTENDED_LIMIT;
        loop {
            let error = match self.try_migrate(left).await {
                Ok(()) => return self.unattended().verify_service_role().await,
                Err(error) => error,
            };
            tokio::time::sleep(MIGRATE_PAUSE).await;
            left = UNATTENDED_LIMIT.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(format!(
                    "schema: no success within {} seconds: {error}",
                    UNATTENDED_LIMIT.as_secs()
                ));
            }
        }
    }

    async fn try_migrate(&self, connect_limit: Duration) -> Result<(), String> {
        let mut client = self.admin_within(connect_limit).await?;
        let tx = client
            .transaction()
            .await
            .map_err(|error| error.to_string())?;
        tx.execute("select pg_advisory_xact_lock($1)", &[&MIGRATE_LOCK])
            .await
            .map_err(|error| error.to_string())?;
        tx.batch_execute(
            "create table if not exists schema_migrations (version integer primary key, applied_at timestamptz not null default now())",
        )
        .await
        .map_err(|error| error.to_string())?;
        for (version, sql) in MIGRATIONS {
            let applied = tx
                .query_opt(
                    "select 1 from schema_migrations where version = $1",
                    &[&version],
                )
                .await
                .map_err(|error| error.to_string())?;
            if applied.is_none() {
                tx.batch_execute(sql)
                    .await
                    .map_err(|error| format!("migration {version}: {error}"))?;
                tx.execute(
                    "insert into schema_migrations (version) values ($1)",
                    &[&version],
                )
                .await
                .map_err(|error| error.to_string())?;
            }
        }
        self.grant_service_role(&tx).await?;
        tx.commit().await.map_err(|error| error.to_string())
    }

    async fn grant_service_role(&self, tx: &Transaction<'_>) -> Result<(), String> {
        let (role, password) = match &self.service_user {
            Some((user, password)) => (user.clone(), Some(password.clone())),
            None => (FALLBACK_SERVICE_ROLE.to_string(), None),
        };
        let exists = tx
            .query_opt("select 1 from pg_roles where rolname = $1", &[&role])
            .await
            .map_err(|error| error.to_string())?;
        if exists.is_none() {
            let attributes = "nosuperuser nocreatedb nocreaterole nobypassrls noreplication";
            let statement: String = match &password {
                Some(password) => tx
                    .query_one(
                        "select format('create role %I login password %L ' || $3, $1::text, $2::text)",
                        &[&role, password, &attributes],
                    )
                    .await
                    .map_err(|error| error.to_string())?
                    .get(0),
                None => format!("create role {role} nologin {attributes}"),
            };
            tx.batch_execute(&statement)
                .await
                .map_err(|error| error.to_string())?;
        }
        if self.service_user.is_none() {
            tx.batch_execute(&format!("grant {role} to current_user"))
                .await
                .map_err(|error| error.to_string())?;
        }
        tx.batch_execute(&format!(
            "grant usage on schema public to {role};
             grant select, insert, update, delete on all tables in schema public to {role};
             revoke update, delete, truncate on audit from {role};
             revoke insert, update, delete, truncate on schema_migrations from {role};
             grant usage, select on all sequences in schema public to {role};
             grant execute on function who_asks(text[], text[], text[]) to {role};"
        ))
        .await
        .map_err(|error| error.to_string())
    }

    pub async fn verify_service_role(&self) -> Result<(), String> {
        let conn = self.pool.get(self.connect_limit).await?;
        let row = conn
            .query_one(
                "select current_user::text, r.rolsuper, r.rolbypassrls, \
                 (select count(*) from pg_tables t where t.schemaname = 'public' and t.tableowner = current_user), \
                 pg_has_role(current_user, (select tableowner from pg_tables where schemaname = 'public' and tablename = 'audit'), 'member'), \
                 current_setting('server_version_num')::int \
                 from pg_roles r where r.rolname = current_user",
                &[],
            )
            .await
            .map_err(|error| error.to_string())?;
        let version: i32 = row.get(5);
        if version < OLDEST_SERVER {
            return Err("the database is older than PostgreSQL 17, which cannot end a transaction that takes too long".to_string());
        }
        let user: String = row.get(0);
        let superuser: bool = row.get(1);
        let bypass: bool = row.get(2);
        let owned: i64 = row.get(3);
        let owner_member: bool = row.get(4);
        if superuser || bypass || owned > 0 || owner_member {
            return Err(format!(
                "the service role `{user}` could bypass row level security"
            ));
        }
        Ok(())
    }

    pub async fn ping(&self) -> Result<(), SyncError> {
        let conn = self.conn().await?;
        conn.simple_query("select 1").await.map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport() -> Transport {
        Transport::new(false, None).expect("transport")
    }

    #[test]
    fn a_pool_connection_carries_the_statement_timeout_and_the_keepalive_settings() {
        let config =
            configure("postgres://u:p@127.0.0.1:5432/d", None, &transport()).expect("a valid url");
        let expected = format!(
            "-c jit=off -c statement_timeout={}",
            STATEMENT_TIMEOUT.as_millis()
        );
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
        let config = configure(
            "postgres://u:p@127.0.0.1:5432/d?options=-c%20statement_timeout%3D600000",
            None,
            &transport(),
        )
        .expect("a valid url");
        let expected = format!(
            "-c statement_timeout=600000 -c jit=off -c statement_timeout={}",
            STATEMENT_TIMEOUT.as_millis()
        );
        assert_eq!(config.get_options(), Some(expected.as_str()));
    }
}
