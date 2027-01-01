use crate::db::{db_err, Db};
use crate::locks::{self, Space, HOLD_LIMIT};
use crate::wire::{unavailable, SyncError};
use std::cell::Cell;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Transaction};

pub(crate) const OPERATOR: &str = "operator";
pub(crate) const PROJECT_ROW: &str = "select 1 from projects where id = $1 for update";
pub(crate) const TRIES: usize = 10;
const PAUSE: Duration = Duration::from_millis(200);
/// What changing a row weighs, and an edge that goes with it.
pub(crate) const ROW: usize = 10;
pub(crate) const EDGE: usize = 1;
const FIRST_LOT: usize = 100 * ROW;
const LARGEST_LOT: usize = 2000 * ROW;
const SHORT_STEP: Duration = Duration::from_millis(100);
const LONG_STEP: Duration = Duration::from_millis(250);
const LEAST_REST: Duration = Duration::from_millis(20);

/// What ends one try of an operator's command: something that will be over, such
/// as a lock somebody held too long, told in words for the operator, or a
/// failure.
pub(crate) enum Stop {
    Held(String),
    Failed(SyncError),
}

impl From<SyncError> for Stop {
    fn from(error: SyncError) -> Stop {
        Stop::Failed(error)
    }
}

impl Stop {
    /// The error of a command that gave up, which `done` says the outcome of.
    pub(crate) fn after_all_tries(self, command: &str, done: &str) -> SyncError {
        match self {
            Stop::Held(held) => unavailable(format!(
                "{command} gave up after {TRIES} tries and {done}: {held}"
            )),
            Stop::Failed(error) => error,
        }
    }
}

/// What a failed statement means for a try. A lock that was not to be had is over
/// some time, and so is a row that somebody else just wrote under the same key.
pub(crate) fn stopped(what: &str, error: Error) -> Stop {
    match error.code() {
        Some(&SqlState::LOCK_NOT_AVAILABLE) => {
            Stop::Held(format!("{what} was held by something else"))
        }
        Some(&SqlState::UNIQUE_VIOLATION) => {
            Stop::Held(format!("{what} was just written by somebody else"))
        }
        _ => Stop::Failed(db_err(error)),
    }
}

/// One thing a step changes, and what that weighs.
pub(crate) struct Item {
    pub key: String,
    pub weight: usize,
}

/// Since when a step holds something, and how much of that went by however small
/// its lot is, which says nothing about how large the next may be.
pub(crate) struct Held {
    pub since: Instant,
    pub fixed: Duration,
}

/// How many of the items one lot takes, at least one.
fn lot(items: &[Item], most: usize) -> usize {
    let mut weight = 0;
    let fitting = items
        .iter()
        .take_while(|item| {
            weight += item.weight;
            weight <= most
        })
        .count();
    fitting.max(1).min(items.len())
}

/// Takes the locks of one try of an operator's command, which waits for all of
/// them together no longer than a caller may hold one.
pub(crate) struct Try<'a> {
    tx: &'a Transaction<'a>,
    until: Cell<Instant>,
}

impl<'a> Try<'a> {
    pub(crate) fn new(tx: &'a Transaction<'a>) -> Try<'a> {
        Try {
            tx,
            until: Cell::new(Instant::now() + HOLD_LIMIT),
        }
    }

    pub(crate) async fn get<T>(
        &self,
        what: &str,
        waiting: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Stop> {
        let left = self.until.get().saturating_duration_since(Instant::now());
        self.wait_at_most(left.as_millis().max(1)).await?;
        waiting.await.map_err(|error| stopped(what, error))
    }

    pub(crate) async fn run(
        &self,
        what: &str,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Stop> {
        self.get(what, self.tx.execute(sql, params)).await
    }

    /// Starts the time of the transaction. What it still has to wait for may take
    /// half of that, so that it learns what was held before the time is over.
    async fn limit(&self) -> Result<(), SyncError> {
        let until = Instant::now() + HOLD_LIMIT / 2;
        self.until.set(self.until.get().min(until));
        locks::limit(self.tx).await
    }

    async fn lock(&self, space: Space, project: &str) -> Result<(), Stop> {
        let lock = locks::take(self.tx, space, locks::number(project));
        self.get(&format!("the project {project}"), lock).await
    }

    /// The turn of a project, which comes before its door and its row, and from
    /// which on the transaction has its time.
    pub(crate) async fn turn(&self, project: &str) -> Result<(), Stop> {
        self.lock(Space::Moves, project).await?;
        Ok(self.limit().await?)
    }

    /// The row of a project, from which on the transaction has its time, for what
    /// ends no access.
    pub(crate) async fn project(&self, project: &str) -> Result<(), Stop> {
        self.lock(Space::Doors, project).await?;
        self.project_to_end(project).await
    }

    /// The same for what ends somebody's access, past the door.
    pub(crate) async fn project_to_end(&self, project: &str) -> Result<(), Stop> {
        self.lock(Space::Projects, project).await?;
        self.run(&format!("the project {project}"), PROJECT_ROW, &[&project])
            .await?;
        Ok(self.limit().await?)
    }

    async fn wait_at_most(&self, millis: u128) -> Result<(), SyncError> {
        crate::db::set(self.tx, "lock_timeout", &millis.to_string()).await
    }

    pub(crate) async fn ready(self) -> Result<Instant, SyncError> {
        self.wait_at_most(0).await?;
        Ok(Instant::now())
    }
}

/// The database owner's connection of one operator's command. The database
/// closes it when a transaction runs out of its time, and the next try opens
/// another.
pub(crate) struct Operator<'a> {
    db: &'a Db,
    client: Client,
    lot: usize,
}

impl<'a> Operator<'a> {
    pub(crate) async fn new(db: &'a Db) -> Result<Operator<'a>, SyncError> {
        Ok(Operator {
            db,
            client: db.admin().await.map_err(db_err)?,
            lot: FIRST_LOT,
        })
    }

    pub(crate) async fn client(&mut self) -> Result<&mut Client, Stop> {
        if self.client.is_closed() {
            self.client = self.db.admin().await.map_err(|error| {
                Stop::Held(format!("the database did not take a connection: {error}"))
            })?;
        }
        Ok(&mut self.client)
    }

    async fn once<T>(
        &mut self,
        act: &mut impl AsyncFnMut(&Transaction<'_>) -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        let tx = self.client().await?.transaction().await.map_err(db_err)?;
        let done = act(&tx).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(done)
    }

    /// What held a try that may be made again, or the failure that ends the
    /// command. Says too whether the try ran out of its time.
    async fn again(&mut self, stop: Stop) -> Result<(String, bool), Stop> {
        match stop {
            Stop::Held(held) => Ok((held, false)),
            Stop::Failed(error) if self.client.simple_query("").await.is_ok() => {
                Err(Stop::Failed(error))
            }
            Stop::Failed(_) => Ok((
                format!(
                    "the database closed the connection, as it does with a try that takes over {} milliseconds",
                    HOLD_LIMIT.as_millis()
                ),
                true,
            )),
        }
    }

    /// Does one transaction, and does it again until every lock was free and the
    /// time was enough. An answer that got lost may hide a commit, so `act` has
    /// to find out for itself what is done already.
    pub(crate) async fn step<T>(
        &mut self,
        mut act: impl AsyncFnMut(&Transaction<'_>) -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        let mut last = String::new();
        for _ in 0..TRIES {
            match self.once(&mut act).await {
                Ok(done) => return Ok(done),
                Err(stop) => (last, _) = self.again(stop).await?,
            }
            tokio::time::sleep(PAUSE).await;
        }
        Err(Stop::Held(last))
    }

    /// Waits until everything is over that is in a name now, as the second part of
    /// an ending.
    pub(crate) async fn settled(&mut self, name: &str) -> Result<(), Stop> {
        let settled = locks::settled(self.client().await?, name).await;
        settled.map_err(|_| {
            Stop::Held(format!(
                "something sent by {name} before does not come to its end"
            ))
        })
    }

    /// Waits until everything is over that is adding a member of that name now.
    pub(crate) async fn added(&mut self, name: &str) -> Result<(), Stop> {
        let added = locks::added(self.client().await?, name).await;
        added.map_err(|_| {
            Stop::Held(format!(
                "something that adds {name} to a project does not come to its end"
            ))
        })
    }

    /// Works through `items` in transactions that hold what they take for a part
    /// of a second each, and rests as long after each, so that whoever waits
    /// gets in between. `act` answers since when it holds something, or nothing
    /// to stop here, which makes the answer false.
    pub(crate) async fn steps(
        &mut self,
        items: &[Item],
        mut act: impl AsyncFnMut(&Transaction<'_>, &[&str]) -> Result<Option<Held>, Stop>,
    ) -> Result<bool, Stop> {
        let mut rest = items;
        let mut failed = 0;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(lot(rest, self.lot));
            let now: Vec<&str> = now.iter().map(|item| item.key.as_str()).collect();
            let mut one_lot =
                async |tx: &Transaction<'_>| {
                    let held = act(tx, &now).await?;
                    Ok(held.map(|Held { since, fixed }| {
                        (since, since.elapsed().saturating_sub(fixed))
                    }))
                };
            match self.once(&mut one_lot).await {
                Ok(None) => return Ok(false),
                Ok(Some((since, work))) => {
                    (rest, failed) = (later, 0);
                    let held = since.elapsed();
                    if work > LONG_STEP {
                        self.lot = (self.lot / 2).max(ROW);
                    } else if work < SHORT_STEP {
                        self.lot = (self.lot * 2).min(LARGEST_LOT);
                    }
                    tokio::time::sleep(held.clamp(LEAST_REST, HOLD_LIMIT)).await;
                }
                Err(stop) => {
                    let (last, ran_out) = self.again(stop).await?;
                    failed += 1;
                    if failed == TRIES {
                        return Err(Stop::Held(last));
                    }
                    if ran_out {
                        self.lot = (self.lot / 4).max(ROW);
                    }
                    tokio::time::sleep(PAUSE).await;
                }
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lot_is_weighed_and_never_empty() {
        let items: Vec<Item> = [10, 10, 1010, 10]
            .map(|weight| Item {
                key: String::new(),
                weight,
            })
            .into();
        assert_eq!(lot(&items, 1000), 2);
        assert_eq!(lot(&items[2..], 1000), 1);
        assert_eq!(lot(&items, 5000), 4);
        assert_eq!(lot(&[], 1000), 0);
    }
}
