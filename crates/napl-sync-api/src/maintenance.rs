use crate::auth::{mint_token, principal_ok, project_name_ok, random_bytes, token_hash, Role};
use crate::db::{db_err, Db};
use crate::locks::{self, Mode, Space, HOLD_LIMIT};
use crate::s3::{Listed, ObjectStore};
use crate::wire::{unavailable, usage, SyncError};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Transaction};

pub const DEFAULT_GRACE_DAYS: i32 = 30;
const DEFAULT_RETENTION_DAYS: i32 = 90;
const OPERATOR: &str = "operator";
const ERASURES: &str = "erasures";
const PROJECT_ROW: &str = "select 1 from projects where id = $1 for update";
const TRIES: usize = 10;
const PAUSE: Duration = Duration::from_millis(200);
const SWEEP_ROWS: i64 = 5000;
const UNSTANDING: &str = "(t.expires_at <= now() or (t.standing is not null \
     and not exists (select 1 from standings s where s.id = t.standing)))";
const UNCHAINED: &str =
    "(t.expires_at <= now() or not exists (select 1 from chains c where c.chain = t.chain))";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erased {
    pub tombstone: String,
    pub projects: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collected {
    pub unreachable: u64,
    pub deleted: usize,
    pub expired: u64,
    pub orphaned: u64,
}

/// What ends one try of an operator's command: something that will be over, such
/// as a lock somebody held too long, told in words for the operator, or a
/// failure.
enum Stop {
    Held(String),
    Failed(SyncError),
}

impl From<SyncError> for Stop {
    fn from(error: SyncError) -> Stop {
        Stop::Failed(error)
    }
}

/// Takes the locks of one try of an operator's command, which waits for all of
/// them together no longer than a caller may hold one.
struct Try<'a> {
    tx: &'a Transaction<'a>,
    until: Instant,
}

impl<'a> Try<'a> {
    fn new(tx: &'a Transaction<'a>) -> Try<'a> {
        Try {
            tx,
            until: Instant::now() + HOLD_LIMIT,
        }
    }

    async fn get<T>(
        &self,
        what: &str,
        waiting: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Stop> {
        let left = self.until.saturating_duration_since(Instant::now());
        self.wait_at_most(left.as_millis().max(1)).await?;
        waiting.await.map_err(|error| match error.code() {
            Some(&SqlState::LOCK_NOT_AVAILABLE) => {
                Stop::Held(format!("{what} was held by something else"))
            }
            _ => Stop::Failed(db_err(error)),
        })
    }

    async fn run(
        &self,
        what: &str,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Stop> {
        self.get(what, self.tx.execute(sql, params)).await
    }

    async fn wait_at_most(&self, millis: u128) -> Result<(), SyncError> {
        crate::db::set(self.tx, "lock_timeout", &millis.to_string()).await
    }

    async fn ready(self) -> Result<(), SyncError> {
        self.wait_at_most(0).await
    }
}

fn gave_up(command: &str, held: &str) -> SyncError {
    unavailable(format!(
        "{command} gave up after {TRIES} tries and changed nothing: {held}"
    ))
}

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
        let name = locks::take(tx, Space::Names, locks::number(owner), Mode::Own);
        trying.get(&the_name, name).await?;
        locks::limit(tx).await?;
        trying.run(&the_name, new_name, &[&owner]).await?;
        let row = locks::name_row(tx, owner, Mode::Own);
        trying.get(&the_name, row).await?;
    }
    Ok(trying.ready().await?)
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

async fn provision_once(
    client: &mut Client,
    org: &str,
    project: &str,
    owner: Option<&str>,
    token: &str,
    invitation: Option<&str>,
) -> Result<(), Stop> {
    let tx = client.transaction().await.map_err(db_err)?;
    locked_for_provision(&tx, org, project, owner).await?;
    provision_in(&tx, org, project, owner, token, invitation).await?;
    Ok(tx.commit().await.map_err(db_err)?)
}

/// Whether an earlier try was committed although its answer was lost.
async fn provisioned_already(client: &Client, token: &str) -> Result<bool, SyncError> {
    let made = client
        .query_opt(
            "select 1 from grants where hash = $1",
            &[&token_hash(token)],
        )
        .await
        .map_err(db_err)?;
    Ok(made.is_some())
}

/// Tries until every lock was free and the time of a try was enough. When that
/// time is over the database closes the connection, so the next try opens one.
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
    let mut client = db.admin().await.map_err(db_err)?;
    let mut last = String::new();
    for _ in 0..TRIES {
        if client.is_closed() {
            match db.admin().await {
                Ok(next) => client = next,
                Err(error) => {
                    last = format!("the database did not take a connection: {error}");
                    continue;
                }
            }
            if provisioned_already(&client, &token).await? {
                return Ok(token);
            }
        }
        match provision_once(&mut client, org, project, owner, &token, invitation).await {
            Ok(()) => return Ok(token),
            Err(Stop::Held(held)) => last = held,
            Err(Stop::Failed(error)) => {
                if client.simple_query("").await.is_ok() {
                    return Err(error);
                }
                last = format!(
                    "the database closed the connection, as it does with a try that takes over {} milliseconds",
                    HOLD_LIMIT.as_millis()
                );
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
    Err(gave_up("provision", &last))
}

async fn affected(
    tx: &Transaction<'_>,
    principal: &str,
) -> Result<Vec<(String, String)>, SyncError> {
    let needle = format!("%\"{}\"%", principal.replace('_', "\\_"));
    let approver = format!("%principal:{}\"%", principal.replace('_', "\\_"));
    let rows = tx
        .query(
            "select org, project from members where principal = $1 \
             union select org, project from grants where root = $1 \
             union select org, project from objects where uploaded_by = $1 \
             union select org, project from decision_uploads where principal = $1 \
             union select org, project from decisions where declared_principal = $1 or declared_principal like $2 \
             union select org, project from prompt_refs where principal = $1 \
             union select org, project from refs where updated_by = $1 \
             union select org, project from invitations where principal = $1 or invited_by = $1 \
             union select org, project from policies where updated_by = $1 or document like $3 \
             union select org, project from audit where actor = $1 or before like $2 or after like $2 \
             or before like $3 or after like $3 \
             order by 1, 2",
            &[&principal, &needle, &approver],
        )
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

async fn tombstone_rows(
    tx: &Transaction<'_>,
    principal: &str,
    tombstone: &str,
    alias: &str,
) -> Result<(), SyncError> {
    let quoted = format!("\"{principal}\"");
    let replacement = format!("\"{tombstone}\"");
    let approver = format!("principal:{principal}\"");
    let alias = format!("principal:{alias}\"");
    crate::tenancy::forget_grants(tx, principal).await?;
    tx.execute(
        "delete from invitations where principal = $1 or invited_by = $1",
        &[&principal],
    )
    .await
    .map_err(db_err)?;
    for statement in [
        "update members set principal = $2 where principal = $1",
        "update objects set uploaded_by = $2 where uploaded_by = $1",
        "update decision_uploads set principal = $2 where principal = $1",
        "update refs set updated_by = $2 where updated_by = $1",
        "update policies set updated_by = $2 where updated_by = $1",
        "update audit set actor = $2 where actor = $1",
    ] {
        tx.execute(statement, &[&principal, &tombstone])
            .await
            .map_err(db_err)?;
    }
    tx.execute(
        "update decisions set declared_principal = \
         case when declared_principal = $1 then $2 else replace(declared_principal, $3, $4) end \
         where declared_principal = $1 or position($3 in declared_principal) > 0",
        &[&principal, &tombstone, &quoted, &replacement],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "update policies set document = replace(document, $1, $2) where position($1 in document) > 0",
        &[&approver, &alias],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "update audit set \
         before = replace(replace(before, $1, $2), $3, $4), \
         after = replace(replace(after, $1, $2), $3, $4) \
         where position($1 in coalesce(before, '') || coalesce(after, '')) > 0 \
         or position($3 in coalesce(before, '') || coalesce(after, '')) > 0",
        &[&quoted, &replacement, &approver, &alias],
    )
    .await
    .map_err(db_err)?;
    crate::device::forget_sign_ins(tx, principal).await?;
    for statement in [
        "delete from prompt_refs where principal = $1",
        "delete from approval_failures where principal = $1",
        "delete from principals where id = $1",
    ] {
        tx.execute(statement, &[&principal]).await.map_err(db_err)?;
    }
    Ok(())
}

/// Takes everything an erasure needs before it changes a row: every project
/// that names the principal, then the name, in the order every write takes
/// them. Another project that came to name them meanwhile makes the try fail,
/// for its row can no longer be taken in that order.
async fn locked_for_erasure(
    tx: &Transaction<'_>,
    principal: &str,
) -> Result<Vec<(String, String)>, Stop> {
    locks::own(tx, Space::Service, ERASURES).await?;
    let known = affected(tx, principal).await?;
    let projects: BTreeSet<&String> = known.iter().map(|(_, project)| project).collect();
    let the_name = format!("the name {principal}");
    let trying = Try::new(tx);
    for project in &projects {
        let what = format!("the project {project}");
        trying.run(&what, PROJECT_ROW, &[project]).await?;
    }
    let name = locks::take(tx, Space::Names, locks::number(principal), Mode::Own);
    trying.get(&the_name, name).await?;
    let row = locks::name_row(tx, principal, Mode::Own);
    trying.get(&the_name, row).await?;
    trying.ready().await?;
    let now = affected(tx, principal).await?;
    match now.iter().find(|entry| !known.contains(entry)) {
        Some((_, project)) => Err(Stop::Held(format!(
            "the project {project} just came to name them"
        ))),
        None => Ok(now),
    }
}

pub async fn erase(db: &Db, principal: &str) -> Result<Erased, SyncError> {
    if !principal_ok(principal) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let unique: String = random_bytes::<8>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (tombstone, alias) = (format!("erased:{unique}"), format!("erased-{unique}"));
    let mut client = db.admin().await.map_err(db_err)?;
    let mut last = String::new();
    for _ in 0..TRIES {
        let tx = client.transaction().await.map_err(db_err)?;
        match locked_for_erasure(&tx, principal).await {
            Ok(projects) => {
                let projects = erase_in(&tx, principal, projects, &tombstone, &alias).await?;
                tx.commit().await.map_err(db_err)?;
                return Ok(Erased {
                    tombstone,
                    projects,
                });
            }
            Err(Stop::Held(held)) => last = held,
            Err(Stop::Failed(error)) => return Err(error),
        }
        tx.rollback().await.map_err(db_err)?;
        tokio::time::sleep(PAUSE).await;
    }
    Err(gave_up("erase", &last))
}

/// The caller holds what `locked_for_erasure` takes. Answers how many projects
/// named the principal.
async fn erase_in(
    tx: &Transaction<'_>,
    principal: &str,
    mut projects: Vec<(String, String)>,
    tombstone: &str,
    alias: &str,
) -> Result<usize, SyncError> {
    crate::db::set(tx, "napl.erasing", "on").await?;
    tombstone_rows(tx, principal, tombstone, alias).await?;
    let count = projects.len();
    if projects.is_empty() {
        projects.push(("-".to_string(), "-".to_string()));
    }
    for (org, project) in &projects {
        tx.execute(
            "insert into audit (org, project, actor, action, target, request_id) \
             values ($1, $2, $3, 'erase', $4, 'operator')",
            &[org, project, &OPERATOR, &tombstone],
        )
        .await
        .map_err(db_err)?;
    }
    Ok(count)
}

async fn reachable(tx: &Transaction<'_>, project: &str) -> Result<Vec<String>, SyncError> {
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
            return Ok(reached.into_iter().collect());
        }
    }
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
    let mut client = db.admin().await.map_err(db_err)?;
    let tx = client.transaction().await.map_err(db_err)?;
    locks::turn(&tx, project).await?;
    crate::cas::lock_project(&tx, project).await?;
    let keep = reachable(&tx, project).await?;
    totals.unreachable += tx
        .execute(
            "update objects set unreachable_since = coalesce(unreachable_since, now()) \
             where project = $1 and not (hash = any($2))",
            &[&project, &keep],
        )
        .await
        .map_err(db_err)?;
    tx.execute(
        "update objects set unreachable_since = null where project = $1 and hash = any($2)",
        &[&project, &keep],
    )
    .await
    .map_err(db_err)?;
    let due: Vec<String> = tx
        .query(
            "select hash from objects where project = $1 and unreachable_since <= now() - make_interval(days => $2) \
             for update",
            &[&project, &grace_days],
        )
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    tx.execute(
        "delete from closed where project = $1 and not (hash = any($2))",
        &[&project, &keep],
    )
    .await
    .map_err(db_err)?;
    for statement in [
        "delete from objects where project = $1 and hash = any($2)",
        "delete from edges where project = $1 and src = any($2)",
    ] {
        tx.execute(statement, &[&project, &due])
            .await
            .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    totals.deleted += due.len();
    for name in &due {
        let tx = client.transaction().await.map_err(db_err)?;
        remove_unindexed(tx, store, org, project, name).await?;
    }
    Ok(())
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
        (
            "grants",
            "(t.expires_at <= now() or not exists (select 1 from grant_standings s where s.id = t.standing))",
        ),
        ("invitations", "expires_at <= now()"),
        ("approval_failures", "at <= now() - interval '1 day'"),
        ("prompt_refs", refs_due.as_str()),
    ] {
        let statement = format!(
            "delete from {table} where ctid = any (array( \
             select t.ctid from {table} t where {due} limit $1 for update of t skip locked))"
        );
        loop {
            let gone = client
                .execute(&statement, &[&SWEEP_ROWS])
                .await
                .map_err(db_err)?;
            expired += gone;
            if gone == 0 {
                break;
            }
        }
    }
    Ok(expired)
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
    for (org, project) in &projects {
        collect_orphans(db, store, org, project, &mut totals).await?;
    }
    Ok(totals)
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
