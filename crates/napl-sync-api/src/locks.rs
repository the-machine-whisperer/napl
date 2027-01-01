use crate::db::{db_err, set, silent, Conn, SILENT};
use crate::wire::{ended_but, unavailable, SyncError};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Transaction};

/// How long a transaction may be in a name or hold a project. The database ends
/// a longer one as a whole, whatever it is doing or waiting for, so whoever ends
/// somebody's access waits no longer than that for what was in flight.
pub const HOLD_LIMIT: Duration = Duration::from_millis(900);
const LOOK_AGAIN: Duration = Duration::from_millis(5);
const PATIENCE: Duration = Duration::from_secs(10);
const ENDING_TRIES: usize = 3;
const ENDING_TIME: Duration = Duration::from_secs(2);
/// How long the first part of an ending may take in all, its tries and commit
/// included, also when the database says nothing.
const FIRST_PART: Duration = Duration::from_millis(4500);

/// What an advisory lock is on. Each kind has a space of numbers of its own, so
/// a name somebody chose never equals a fixed key or a key of another kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    Service = 1,
    Moves = 2,
    Names = 3,
    WrongCodes = 4,
    WebLinks = 5,
    InviterCodes = 6,
    Doors = 7,
    Projects = 8,
    /// Whoever adds a member is in the name here, which the trigger of `members`
    /// sees to.
    Added = 9,
}

/// The number of a key within its space. Two keys may have one number, and then
/// wait for each other.
pub(crate) fn number(key: &str) -> i32 {
    let digest = Sha256::digest(key.as_bytes());
    i32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

/// Waits for a lock until the transaction ends. Waiting is fair: whoever comes
/// later waits behind an earlier one.
pub(crate) async fn take(tx: &Transaction<'_>, space: Space, number: i32) -> Result<(), Error> {
    tx.execute(
        "select pg_advisory_xact_lock($1, $2)",
        &[&(space as i32), &number],
    )
    .await?;
    Ok(())
}

pub(crate) async fn own(tx: &Transaction<'_>, space: Space, key: &str) -> Result<(), SyncError> {
    take(tx, space, number(key)).await.map_err(db_err)
}

fn hold_millis() -> String {
    HOLD_LIMIT.as_millis().to_string()
}

/// Starts the time the transaction has left.
pub(crate) async fn limit(tx: &Transaction<'_>) -> Result<(), SyncError> {
    set(tx, "transaction_timeout", &hold_millis()).await
}

/// Takes the row of a project behind whoever asked for it before, and starts the
/// time the transaction has left. A row alone would go to whoever comes by when
/// it is let go of, and an ending could wait for one after the other.
async fn project_row(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    own(tx, Space::Projects, project).await?;
    tx.query_one(
        "select set_config('transaction_timeout', $2, true) from \
         (select version from projects where id = $1 for update) held",
        &[&project, &hold_millis()],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Takes the row of a project for whatever ends no access. Such transactions
/// line up at the door, so that an ending finds one of them before it and not
/// all.
pub(crate) async fn project_briefly(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    own(tx, Space::Doors, project).await?;
    project_row(tx, project).await
}

/// Takes the row of a project for what ends somebody's access, past the door.
pub(crate) async fn project_to_end(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    project_row(tx, project).await
}

/// The turn of a project, for changes that may take long to judge. They line up
/// here before they go to the project's door, so that other changes wait for one
/// of them and not for all.
pub(crate) async fn turn(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    own(tx, Space::Moves, project).await
}

pub(crate) async fn project_in_turn(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    turn(tx, project).await?;
    project_briefly(tx, project).await
}

/// Does the first part of an ending, or a merge preview's move of its own ref,
/// and does it again when it ran out of its time, so that one slow moment does
/// not keep somebody in or lose the move. A try that ran out has changed nothing and
/// let go of everything.
pub(crate) async fn insist<T, F>(ending: impl Fn() -> F) -> Result<T, SyncError>
where
    F: Future<Output = Result<T, SyncError>>,
{
    let started = Instant::now();
    let mut done = ending().await;
    for _ in 1..ENDING_TRIES {
        let ran_out = matches!(&done, Err(error) if error.outcome == "unavailable");
        if !ran_out || started.elapsed() > ENDING_TIME {
            break;
        }
        done = ending().await;
    }
    done
}

/// Goes into a name, as whoever acts as somebody does before they ask whether
/// they are still let in, and starts the time the transaction has left. Everybody
/// shares a name and nobody owns one, so this waits for nobody and keeps nobody
/// out. It shows whoever ends their access what is in flight.
pub(crate) async fn enter(tx: &Transaction<'_>, name: &str) -> Result<(), SyncError> {
    tx.execute(
        "select set_config('transaction_timeout', $3, true) from \
         (select pg_advisory_xact_lock_shared($1, $2)::text as got offset 0) taken where got is not null",
        &[&(Space::Names as i32), &number(name), &hold_millis()],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub(crate) async fn is_principal(tx: &Transaction<'_>, name: &str) -> Result<bool, SyncError> {
    let found = tx
        .query_opt("select 1 from principals where id = $1", &[&name])
        .await
        .map_err(db_err)?;
    Ok(found.is_some())
}

/// The transactions that are in a name. What was prepared to be committed later
/// has no process and is passed over: nothing here prepares any.
async fn inside(client: &Client, space: Space, name: &str) -> Result<BTreeSet<String>, SyncError> {
    let of: [&(dyn ToSql + Sync); 2] = [&(space as u32), &(number(name) as u32)];
    let look = client.query(
        "select pid || ' ' || virtualtransaction from pg_locks \
         where locktype = 'advisory' and granted and pid is not null and classid = $1 and objid = $2 and objsubid = 2 \
         and database = (select oid from pg_database where datname = current_database())",
        &of,
    );
    let rows = tokio::time::timeout(SILENT, look)
        .await
        .map_err(|_| silent())?
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Waits until everything is over that is in a name now. An ending comes here
/// once it is committed: what asked before that is in the name and is waited
/// for, what asks later is refused. It stands in no queue, so the wait is as long
/// as one transaction may take, however many there are and whoever comes after.
pub(crate) async fn settled(client: &Client, name: &str) -> Result<(), SyncError> {
    settled_in(client, Space::Names, name).await
}

/// The same for whoever is adding a member of that name.
pub(crate) async fn added(client: &Client, name: &str) -> Result<(), SyncError> {
    settled_in(client, Space::Added, name).await
}

async fn settled_in(client: &Client, space: Space, name: &str) -> Result<(), SyncError> {
    let since = Instant::now();
    let mut in_flight = inside(client, space, name).await?;
    while !in_flight.is_empty() {
        if since.elapsed() > PATIENCE {
            return Err(unavailable("a transaction does not come to its end"));
        }
        tokio::time::sleep(LOOK_AGAIN).await;
        let now = inside(client, space, name).await?;
        in_flight.retain(|one| now.contains(one));
    }
    Ok(())
}

/// The first part of an ending, given up when the database falls silent over it.
pub(crate) async fn first_part<T>(
    part: impl Future<Output = Result<T, SyncError>>,
) -> Result<T, SyncError> {
    tokio::time::timeout(FIRST_PART, part)
        .await
        .map_err(|_| silent())?
}

/// What the first part of an ending leaves for the second: the answer, the
/// connection it was committed on and the name to wait for, if it ended
/// anything.
pub(crate) struct Ended<T> {
    pub answer: T,
    pub conn: Conn,
    pub name: Option<String>,
}

/// Ends somebody's access. The first part takes it away and commits, and is done
/// again when it ran out of its time. The second makes sure that nothing let in
/// before still acts. When it cannot, the answer says that the access has ended.
pub(crate) async fn ending<T, F>(first: impl Fn() -> F) -> Result<T, SyncError>
where
    F: Future<Output = Result<Ended<T>, SyncError>>,
{
    let Ended { answer, conn, name } = first_part(insist(first)).await?;
    if let Some(name) = name {
        settled(&conn, &name).await.map_err(ended_but)?;
    }
    Ok(answer)
}
