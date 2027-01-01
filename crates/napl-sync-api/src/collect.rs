use crate::db::{db_err, Db};
use crate::s3::{Listed, ObjectStore};
use crate::steps::{Held, Item, Operator, Stop, Try, EDGE, OPERATOR, ROW};
use crate::wire::SyncError;
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;
use tokio_postgres::{Client, IsolationLevel, Transaction};

pub const DEFAULT_GRACE_DAYS: i32 = 30;
const DEFAULT_RETENTION_DAYS: i32 = 90;
const SWEEP_ROWS: i64 = 5000;
const LOOKS: usize = 10;
const UNSTANDING: &str = "(t.expires_at <= now() or (t.standing is not null \
     and not exists (select 1 from standings s where s.id = t.standing)))";
const UNCHAINED: &str =
    "(t.expires_at <= now() or not exists (select 1 from chains c where c.chain = t.chain))";
/// A token that expired, or whose standing or one of the branches before it was
/// taken away.
const UNMADE: &str = "(t.expires_at <= now() \
     or not exists (select 1 from grant_standings s where s.id = t.standing) \
     or cardinality(t.lineage) <> (select count(*) from grant_branches b where b.id = any(t.lineage)))";
/// A branch whose token is gone and that no token was made with that is left.
const UNNAMED: &str = "not exists (select 1 from grants g where g.branch = t.id) \
     and not exists (select 1 from grants g where g.lineage @> array[t.id])";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collected {
    pub unreachable: u64,
    pub deleted: usize,
    pub expired: u64,
    pub orphaned: u64,
}

/// What a ref, a decision or a move reaches, and how many others each object
/// names.
async fn reachable(
    tx: &Transaction<'_>,
    project: &str,
) -> Result<(BTreeSet<String>, HashMap<String, usize>), SyncError> {
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    let mut kept_by_target: Vec<(String, String)> = Vec::new();
    for row in tx
        .query(
            "select src, dst, role from edges where project = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?
    {
        let (src, dst, role): (String, String, String) = (row.get(0), row.get(1), row.get(2));
        if role == "event" || role == "landing" {
            kept_by_target.push((src.clone(), dst.clone()));
        }
        edges.entry(src).or_default().push(dst);
    }
    let rows = tx
        .query(
            "select value from refs where project = $1 and value is not null \
             union select hash from decisions where project = $1 \
             union select decision from move_decisions where project = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    let mut queue: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    queue.extend(crate::records::listed_by_any_ref(tx, project).await?);
    let mut reached = BTreeSet::new();
    loop {
        while let Some(name) = queue.pop() {
            if reached.insert(name.clone()) {
                queue.extend(edges.get(&name).into_iter().flatten().cloned());
            }
        }
        queue.extend(
            kept_by_target
                .iter()
                .filter(|(source, target)| reached.contains(target) && !reached.contains(source))
                .map(|(source, _)| source.clone()),
        );
        if queue.is_empty() {
            let named = edges.into_iter().map(|(src, dst)| (src, dst.len()));
            return Ok((reached, named.collect()));
        }
    }
}

/// What one look at a project found, which holds nothing while it looks. `state`
/// is what the look depends on; as long as that is the same, so are the lists.
struct Look {
    state: String,
    unreachable: u64,
    marked_but_reached: Vec<Item>,
    to_mark: Vec<Item>,
    due: Vec<Item>,
}

fn one_row(key: String) -> Item {
    Item { key, weight: ROW }
}

/// The refs of a project with the records they list, by the transaction that
/// last wrote each, and which objects count as complete. A move changes the
/// first and whoever prepares one the second.
async fn state_of(tx: &Transaction<'_>, project: &str) -> Result<String, SyncError> {
    let row = tx
        .query_one(
            "select md5(concat( \
             (select string_agg(name || ' ' || xmin::text, ',' order by name) from refs where project = $1), ';', \
             (select count(*) || ' ' || sum(hashtextextended(hash, 0)) from closed where project = $1)))",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    Ok(row.get(0))
}

async fn look(admin: &mut Operator<'_>, project: &str, grace_days: i32) -> Result<Look, Stop> {
    let tx = admin
        .client()
        .await?
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(db_err)?;
    let state = state_of(&tx, project).await?;
    let (keep, named) = reachable(&tx, project).await?;
    let mut found = Look {
        state,
        unreachable: 0,
        marked_but_reached: Vec::new(),
        to_mark: Vec::new(),
        due: Vec::new(),
    };
    for row in tx
        .query(
            "select o.hash, o.unreachable_since is not null, \
             coalesce(o.unreachable_since, now()) <= now() - make_interval(days => $2), c.hash is not null \
             from objects o left join closed c on c.project = o.project and c.hash = o.hash where o.project = $1",
            &[&project, &grace_days],
        )
        .await
        .map_err(db_err)?
    {
        let (hash, marked, due, complete): (String, bool, bool, bool) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        if keep.contains(&hash) {
            if marked {
                found.marked_but_reached.push(one_row(hash));
            }
            continue;
        }
        found.unreachable += 1;
        if !marked || complete {
            found.to_mark.push(one_row(hash.clone()));
        }
        if due {
            let edges = named.get(&hash).copied().unwrap_or_default();
            found.due.push(Item {
                key: hash,
                weight: ROW + edges * EDGE,
            });
        }
    }
    tx.commit().await.map_err(db_err)?;
    Ok(found)
}

/// Takes the turn and the row of a project for one step, and says since when, or
/// nothing when the project is no longer as it was looked at.
async fn as_it_was(
    tx: &Transaction<'_>,
    trying: Try<'_>,
    project: &str,
    state: &str,
) -> Result<Option<Held>, Stop> {
    trying.turn(project).await?;
    trying.project(project).await?;
    let since = trying.ready().await?;
    let same = state_of(tx, project).await? == state;
    Ok(same.then(|| Held {
        since,
        fixed: since.elapsed(),
    }))
}

/// Clears the marks of objects that are reached again, marks the unreachable
/// ones, which are complete no longer, and then deletes the rows of the due ones.
/// Every mark comes before the first deletion, so nothing left counts as complete
/// while something it reaches is gone. Says whether it came to the end or the
/// project changed.
async fn collect_rows(
    admin: &mut Operator<'_>,
    project: &str,
    grace_days: i32,
    mut found: Look,
    deleted: &mut BTreeSet<String>,
) -> Result<bool, Stop> {
    let state = &mut found.state;
    let went_on = admin
        .steps(&found.marked_but_reached, async |tx: &Transaction<'_>, now: &[&str]| {
            let Some(held) = as_it_was(tx, Try::new(tx), project, state).await? else {
                return Ok(None);
            };
            tx.execute(
                "update objects set unreachable_since = null where project = $1 and hash = any ($2)",
                &[&project, &now],
            )
            .await
            .map_err(db_err)?;
            Ok(Some(held))
        })
        .await?
        && admin
            .steps(&found.to_mark, async |tx: &Transaction<'_>, now: &[&str]| {
                let Some(mut held) = as_it_was(tx, Try::new(tx), project, state).await? else {
                    return Ok(None);
                };
                for statement in [
                    "update objects set unreachable_since = now() \
                     where project = $1 and hash = any ($2) and unreachable_since is null",
                    "delete from closed where project = $1 and hash = any ($2)",
                ] {
                    tx.execute(statement, &[&project, &now]).await.map_err(db_err)?;
                }
                let looking = Instant::now();
                *state = state_of(tx, project).await?;
                held.fixed += looking.elapsed();
                Ok(Some(held))
            })
            .await?;
    if !went_on {
        return Ok(false);
    }
    admin
        .steps(&found.due, async |tx: &Transaction<'_>, now: &[&str]| {
            let trying = Try::new(tx);
            trying
                .run(
                    &format!("the byte count of the project {project}"),
                    "select 1 from project_usage where project = $1 for update",
                    &[&project],
                )
                .await?;
            let Some(held) = as_it_was(tx, trying, project, state).await? else {
                return Ok(None);
            };
            let gone: Vec<String> = tx
                .query(
                    "delete from objects where project = $1 and hash = any ($2) \
                     and unreachable_since <= now() - make_interval(days => $3) returning hash",
                    &[&project, &now, &grace_days],
                )
                .await
                .map_err(db_err)?
                .iter()
                .map(|row| row.get(0))
                .collect();
            tx.execute(
                "delete from edges where project = $1 and src = any ($2)",
                &[&project, &gone],
            )
            .await
            .map_err(db_err)?;
            deleted.extend(gone);
            Ok(Some(held))
        })
        .await
}

/// Looks at the project without holding it and then changes it in short steps,
/// each of which first makes sure that the look still holds. When it does not, it
/// looks again. What is left after so many looks, or while something else holds
/// the project, waits for the next `gc`.
async fn collect_in_steps(
    admin: &mut Operator<'_>,
    project: &str,
    grace_days: i32,
    totals: &mut Collected,
    deleted: &mut BTreeSet<String>,
) -> Result<(), Stop> {
    let before = totals.unreachable;
    for _ in 0..LOOKS {
        let found = look(admin, project, grace_days).await?;
        totals.unreachable = before + found.unreachable;
        if collect_rows(admin, project, grace_days, found, deleted).await? {
            return Ok(());
        }
    }
    Err(Stop::Held(format!(
        "the project {project} went on changing"
    )))
}

/// The rows of due objects go first and for good, then their bytes, each while
/// its name is held. Stopping in between leaves bytes without a row, which a
/// later `gc` removes, and never a row without bytes.
async fn collect_project(
    db: &Db,
    store: &ObjectStore,
    org: &str,
    project: &str,
    grace_days: i32,
    totals: &mut Collected,
) -> Result<(), SyncError> {
    let mut admin = Operator::new(db).await?;
    let mut deleted = BTreeSet::new();
    let done = collect_in_steps(&mut admin, project, grace_days, totals, &mut deleted).await;
    totals.deleted += deleted.len();
    let mut client = db.admin().await.map_err(db_err)?;
    for name in &deleted {
        let tx = client.transaction().await.map_err(db_err)?;
        remove_unindexed(tx, store, org, project, name).await?;
    }
    match done {
        Ok(()) => Ok(()),
        Err(Stop::Held(held)) => {
            eprintln!("the rest of the project {project} waits for the next gc: {held}");
            Ok(())
        }
        Err(Stop::Failed(error)) => Err(error),
    }
}

/// Removes the bytes of a name that has no row, and says whether it did. The
/// insert takes the name's row for the length of the transaction, which is
/// rolled back, so nobody indexes the name while its bytes go.
pub(crate) async fn remove_unindexed(
    tx: Transaction<'_>,
    store: &ObjectStore,
    org: &str,
    project: &str,
    name: &str,
) -> Result<bool, SyncError> {
    let free = tx
        .execute(
            "insert into objects (org, project, hash, kind, size, uploaded_by) values ($1, $2, $3, 'blob', 0, $4) \
             on conflict do nothing",
            &[&org, &project, &name, &OPERATOR],
        )
        .await
        .map_err(db_err)?
        == 1;
    if free {
        store.delete(project, name).await?;
    }
    tx.rollback().await.map_err(db_err)?;
    Ok(free)
}

async fn collect_orphans(
    db: &Db,
    store: &ObjectStore,
    org: &str,
    project: &str,
    totals: &mut Collected,
) -> Result<(), SyncError> {
    let mut client = db.admin().await.map_err(db_err)?;
    let mut after: Option<String> = None;
    loop {
        let page = store.list(project, after.as_deref()).await?;
        let (names, written): (Vec<String>, Vec<String>) = page
            .objects
            .into_iter()
            .map(|Listed { name, written }| (name, written))
            .unzip();
        let due = client
            .query(
                "select listed.hash from unnest($2::text[], $3::text[]) as listed (hash, written) \
                 where listed.written::timestamptz <= now() - interval '1 day' \
                 and not exists (select 1 from objects o where o.project = $1 and o.hash = listed.hash)",
                &[&project, &names, &written],
            )
            .await
            .map_err(db_err)?;
        for row in &due {
            let name: String = row.get(0);
            let tx = client.transaction().await.map_err(db_err)?;
            if remove_unindexed(tx, store, org, project, &name).await? {
                totals.orphaned += 1;
            }
        }
        after = page.next;
        if after.is_none() {
            return Ok(());
        }
    }
}

/// Deletes what has expired and what was ended, whose support is gone and never
/// comes back, a few thousand rows at a time, and leaves a row
/// that another transaction holds to the next `gc`: it waits for nobody, so it
/// may take rows in any order.
async fn sweep(db: &Db) -> Result<u64, SyncError> {
    let client = db.admin().await.map_err(db_err)?;
    let refs_due = format!(
        "created_at <= now() - make_interval(days => coalesce( \
         (select p.retention_days from policies p where p.project = t.project), {DEFAULT_RETENTION_DAYS}))"
    );
    let mut expired = 0;
    for (table, due) in [
        ("chains", UNSTANDING),
        ("sessions", UNCHAINED),
        ("refresh_tokens", UNCHAINED),
        ("web_links", UNCHAINED),
        ("web_sessions", UNCHAINED),
        ("device_codes", UNSTANDING),
        ("grants", UNMADE),
        ("invitations", "expires_at <= now()"),
        ("approval_failures", "at <= now() - interval '1 day'"),
        ("prompt_refs", refs_due.as_str()),
    ] {
        expired += sweep_out(&client, table, due).await?;
    }
    sweep_out(&client, "grant_branches", UNNAMED).await?;
    Ok(expired)
}

/// Deletes the rows of a table that are due and nobody holds, and says how many.
async fn sweep_out(client: &Client, table: &str, due: &str) -> Result<u64, SyncError> {
    let statement = format!(
        "delete from {table} where ctid = any (array( \
         select t.ctid from {table} t where {due} limit $1 for update of t skip locked))"
    );
    let mut swept = 0;
    loop {
        let gone = client
            .execute(&statement, &[&SWEEP_ROWS])
            .await
            .map_err(db_err)?;
        swept += gone;
        if gone == 0 {
            return Ok(swept);
        }
    }
}

pub async fn gc(db: &Db, store: &ObjectStore, grace_days: i32) -> Result<Collected, SyncError> {
    let client = db.admin().await.map_err(db_err)?;
    let projects: Vec<(String, String)> = client
        .query("select org, id from projects order by id", &[])
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let mut totals = Collected::default();
    for (org, project) in &projects {
        collect_project(db, store, org, project, grace_days, &mut totals).await?;
    }
    totals.expired = sweep(db).await?;
    for name in crate::erasure::open(&client).await? {
        eprintln!("the erasure of {name} is not finished: run `erase --principal {name}` again");
    }
    for (org, project) in &projects {
        collect_orphans(db, store, org, project, &mut totals).await?;
    }
    Ok(totals)
}
