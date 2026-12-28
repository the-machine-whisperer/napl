use crate::db::{db_err, set};
use crate::wire::{unavailable, SyncError};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_postgres::{Error, Transaction};

/// How long a transaction may hold what ending somebody's access needs. The
/// database ends a longer one as a whole, whatever it is doing or waiting for,
/// within the second the holder of an ended name may cost.
pub const HOLD_LIMIT: Duration = Duration::from_millis(900);
const ROUNDS: usize = 8;
const ENDING_TRIES: usize = 3;
const ENDING_TIME: Duration = Duration::from_secs(2);

/// What an advisory lock is on. Each kind has a space of numbers of its own, so
/// a name somebody chose never equals a fixed key or a key of another kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    Service = 1,
    Moves = 2,
    Names = 3,
    WrongCodes = 4,
    WebLinks = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Share,
    Own,
}

/// The number of a key within its space. Two keys may have one number, and then
/// wait for each other.
pub(crate) fn number(key: &str) -> i32 {
    let digest = Sha256::digest(key.as_bytes());
    i32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

fn function(mode: Mode) -> &'static str {
    match mode {
        Mode::Share => "pg_advisory_xact_lock_shared",
        Mode::Own => "pg_advisory_xact_lock",
    }
}

/// Waits for a lock until the transaction ends. Waiting is fair: whoever comes
/// later, to share or not, waits behind an earlier one.
pub(crate) async fn take(
    tx: &Transaction<'_>,
    space: Space,
    number: i32,
    mode: Mode,
) -> Result<(), Error> {
    let sql = format!("select {}($1, $2)", function(mode));
    tx.execute(&sql, &[&(space as i32), &number]).await?;
    Ok(())
}

pub(crate) async fn own(tx: &Transaction<'_>, space: Space, key: &str) -> Result<(), SyncError> {
    take(tx, space, number(key), Mode::Own)
        .await
        .map_err(db_err)
}

fn hold_millis() -> String {
    HOLD_LIMIT.as_millis().to_string()
}

/// Starts the time the transaction has left.
pub(crate) async fn limit(tx: &Transaction<'_>) -> Result<(), SyncError> {
    set(tx, "transaction_timeout", &hold_millis()).await
}

const START: &str = "set_config('transaction_timeout', $3, true)";

/// The lock as something to select from, so that what is selected is worked out
/// once the lock is there.
fn taken(mode: Mode) -> String {
    format!(
        "(select {}($1, $2)::text as got offset 0) taken where got is not null",
        function(mode)
    )
}

/// Takes a lock and starts the time the transaction has left, in one statement.
/// The first lock starts it, a later one changes nothing.
async fn take_briefly(
    tx: &Transaction<'_>,
    space: Space,
    number: i32,
    mode: Mode,
) -> Result<(), SyncError> {
    tx.execute(
        &format!("select {START} from {}", taken(mode)),
        &[&(space as i32), &number, &hold_millis()],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Takes the row of a project for a caller, and starts the time the transaction
/// has left.
pub(crate) async fn project_briefly(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    tx.query_one(
        "select set_config('transaction_timeout', $2, true) from \
         (select version from projects where id = $1 for update) held",
        &[&project, &hold_millis()],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The turn of a project, for changes that may take long to judge. They line up
/// here before they take the project's row, so that whoever ends somebody's
/// access waits for one of them and not for all.
pub(crate) async fn turn(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    own(tx, Space::Moves, project).await
}

pub(crate) async fn project_in_turn(tx: &Transaction<'_>, project: &str) -> Result<(), SyncError> {
    turn(tx, project).await?;
    project_briefly(tx, project).await
}

fn strength(mode: Mode) -> &'static str {
    match mode {
        Mode::Share => "key share",
        Mode::Own => "update",
    }
}

/// Does what ends somebody's access, and does it again when it ran out of its
/// time, so that one slow moment does not keep them in. A try that ran out has
/// changed nothing and let go of everything.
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

pub(crate) async fn name_row(tx: &Transaction<'_>, name: &str, mode: Mode) -> Result<bool, Error> {
    let held = tx
        .query_opt(
            &format!(
                "select 1 from principals where id = $1 for {}",
                strength(mode)
            ),
            &[&name],
        )
        .await?;
    Ok(held.is_some())
}

/// Takes a principal's name, known or not, and says whether there is such a
/// principal. Ending a sign-in owns the name that making or using one shares,
/// so what was in flight is either there to be deleted or finds nothing to go
/// on from.
pub(crate) async fn name(tx: &Transaction<'_>, name: &str, mode: Mode) -> Result<bool, SyncError> {
    take_briefly(tx, Space::Names, number(name), mode).await?;
    name_row(tx, name, mode).await.map_err(db_err)
}

/// Shares one name as `name` does, in one statement, for whoever does not ask
/// whether there is such a principal.
async fn share(tx: &Transaction<'_>, name: &str) -> Result<(), SyncError> {
    let sql = format!(
        "select {START}, (select 1 from principals where id = $4 and got is not null for key share) from {}",
        taken(Mode::Share)
    );
    let space = Space::Names as i32;
    tx.execute(&sql, &[&space, &number(name), &hold_millis(), &name])
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Shares the name of whoever acts and owns the name the write is about. It
/// waits for one of them at a time and holds neither while it does: when the
/// second is not free at once it lets go of the first and waits for the second.
/// So whoever the names belong to, no two transactions deadlock over them, and
/// waiting costs nothing of the time that is left.
pub(crate) async fn names(
    tx: &Transaction<'_>,
    acting: Option<&str>,
    about: Option<&str>,
) -> Result<(), SyncError> {
    match (acting, about) {
        (None, None) => Ok(()),
        (Some(acting), None) => share(tx, acting).await,
        (None, Some(about)) => name(tx, about, Mode::Own).await.map(|_| ()),
        (Some(acting), Some(about)) => two_names(tx, acting, about).await,
    }
}

async fn two_names(tx: &Transaction<'_>, acting: &str, about: &str) -> Result<(), SyncError> {
    let both = [(number(about), Mode::Own), (number(acting), Mode::Share)];
    if both[0].0 == both[1].0 {
        take_briefly(tx, Space::Names, both[0].0, Mode::Own).await?;
        return two_rows(tx, acting, about).await;
    }
    for round in 0..ROUNDS {
        let (first, second) = (both[round % 2], both[(round + 1) % 2]);
        tx.batch_execute("savepoint names").await.map_err(db_err)?;
        take_briefly(tx, Space::Names, first.0, first.1).await?;
        if free(tx, second.0, second.1).await? {
            return two_rows(tx, acting, about).await;
        }
        tx.batch_execute("rollback to savepoint names")
            .await
            .map_err(db_err)?;
    }
    Err(unavailable("somebody else is changing these people"))
}

async fn two_rows(tx: &Transaction<'_>, acting: &str, about: &str) -> Result<(), SyncError> {
    for (name, mode) in BTreeMap::from([(acting, Mode::Share), (about, Mode::Own)]) {
        name_row(tx, name, mode).await.map_err(db_err)?;
    }
    Ok(())
}

/// Takes the lock of a name if nobody is in the way.
async fn free(tx: &Transaction<'_>, number: i32, mode: Mode) -> Result<bool, SyncError> {
    let sql = match mode {
        Mode::Share => "select pg_try_advisory_xact_lock_shared($1, $2)",
        Mode::Own => "select pg_try_advisory_xact_lock($1, $2)",
    };
    let row = tx
        .query_one(sql, &[&(Space::Names as i32), &number])
        .await
        .map_err(db_err)?;
    Ok(row.get(0))
}
