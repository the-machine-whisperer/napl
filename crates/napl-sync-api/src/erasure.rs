use crate::auth::{principal_ok, random_bytes};
use crate::db::{db_err, Db};
use crate::locks::{self, Space};
use crate::steps::{stopped, Held, Item, Operator, Stop, Try, OPERATOR, ROW};
use crate::wire::{usage, SyncError};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_postgres::{Client, Transaction};

const ERASURES: &str = "erasures";
const NOWHERE: &str = "-";
const FOUND_AT_ONCE: i64 = 50_000;
const LEFT_OPEN: &str = "ended their access but left some of their rows, run it again to finish";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erased {
    pub tombstone: String,
    pub projects: usize,
}

/// What a step holds besides the rows it changes: nothing, for rows that hang on
/// what the erasure ended and rows nobody changes, the project's row, or its
/// turn too, for objects, whose rows `gc` changes many of at a time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Under {
    Nothing,
    Project,
    Turn,
}

/// The rows of one table that name somebody. `w` holds the name and what stands
/// in for it, `t` is the table, and no change means that the row goes. `key`
/// finds a row again however it was changed meanwhile, within its project. Where
/// somebody else can go on writing rows that name the person (`named_by_others`)
/// they are listed once: a row that comes later is not the erasure's.
struct Rows {
    table: &'static str,
    under: Under,
    of_a_project: bool,
    named_by_others: bool,
    key: Key,
    due: &'static str,
    goes_if: Option<&'static str>,
    change: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum Key {
    Text(&'static str),
    Number(&'static str),
    Place,
}

impl Key {
    fn column(self) -> &'static str {
        match self {
            Key::Text(column) | Key::Number(column) => column,
            Key::Place => "ctid",
        }
    }

    fn list(self) -> &'static str {
        match self {
            Key::Text(_) => "text[]",
            Key::Number(_) => "bigint[]",
            Key::Place => "tid[]",
        }
    }
}

const WHO: &str =
    "with w as (select $1::text as name, $2::text as tombstone, $3::bigint as ended_at, \
     '\"' || $1::text || '\"' as quoted, '\"' || $2::text || '\"' as replacement, \
     'principal:' || $1::text || '\"' as approver, 'principal:' || replace($2::text, ':', '-') || '\"' as alias)";

const fn rewritten(
    table: &'static str,
    under: Under,
    key: Key,
    due: &'static str,
    change: &'static str,
) -> Rows {
    Rows {
        table,
        under,
        of_a_project: true,
        named_by_others: false,
        key,
        due,
        goes_if: None,
        change: Some(change),
    }
}

const fn gone(table: &'static str, of_a_project: bool, key: Key, due: &'static str) -> Rows {
    Rows {
        table,
        under: Under::Nothing,
        of_a_project,
        named_by_others: false,
        key,
        due,
        goes_if: None,
        change: None,
    }
}

const fn listed_once(rows: Rows) -> Rows {
    Rows {
        named_by_others: true,
        ..rows
    }
}

/// Every place that names a person. The memberships come first, so that an
/// approval of theirs counts for nobody while their rows bear two names. Where
/// the tombstone is a member already, from an erasure that stopped, a membership
/// given anew goes.
const PLACES: [Rows; 16] = [
    Rows {
        goes_if: Some(
            "exists (select 1 from members o where o.project = t.project and o.principal = w.tombstone)",
        ),
        ..listed_once(rewritten(
            "members",
            Under::Project,
            Key::Text("project"),
            "t.principal = w.name",
            "principal = w.tombstone",
        ))
    },
    Rows {
        under: Under::Project,
        ..listed_once(gone(
            "invitations",
            true,
            Key::Text("principal"),
            "(t.principal = w.name or t.invited_by = w.name)",
        ))
    },
    rewritten(
        "objects",
        Under::Turn,
        Key::Text("hash"),
        "t.uploaded_by = w.name",
        "uploaded_by = w.tombstone",
    ),
    rewritten(
        "decision_uploads",
        Under::Project,
        Key::Text("hash"),
        "t.principal = w.name",
        "principal = w.tombstone",
    ),
    listed_once(rewritten(
        "decisions",
        Under::Project,
        Key::Text("hash"),
        "(t.declared_principal = w.name or position(w.quoted in t.declared_principal) > 0)",
        "declared_principal = case when t.declared_principal = w.name then w.tombstone \
         else replace(t.declared_principal, w.quoted, w.replacement) end",
    )),
    rewritten(
        "refs",
        Under::Project,
        Key::Text("name"),
        "t.updated_by = w.name",
        "updated_by = w.tombstone",
    ),
    listed_once(rewritten(
        "policies",
        Under::Project,
        Key::Text("project"),
        "(t.updated_by = w.name or position(w.approver in t.document) > 0)",
        "updated_by = case when t.updated_by = w.name then w.tombstone else t.updated_by end, \
         document = replace(t.document, w.approver, w.alias)",
    )),
    rewritten(
        "audit",
        Under::Nothing,
        Key::Number("seq"),
        "t.seq <= w.ended_at and (t.actor = w.name \
         or position(w.quoted in coalesce(t.before, '') || coalesce(t.after, '')) > 0 \
         or position(w.approver in coalesce(t.before, '') || coalesce(t.after, '')) > 0)",
        "actor = case when t.actor = w.name then w.tombstone else t.actor end, \
         before = replace(replace(t.before, w.quoted, w.replacement), w.approver, w.alias), \
         after = replace(replace(t.after, w.quoted, w.replacement), w.approver, w.alias)",
    ),
    gone("grants", true, Key::Text("hash"), "t.root = w.name"),
    gone("prompt_refs", true, Key::Place, "t.principal = w.name"),
    gone("sessions", false, Key::Text("hash"), "t.principal = w.name"),
    gone(
        "refresh_tokens",
        false,
        Key::Text("hash"),
        "t.principal = w.name",
    ),
    gone("web_links", false, Key::Text("hash"), "t.principal = w.name"),
    gone(
        "web_sessions",
        false,
        Key::Text("hash"),
        "t.principal = w.name",
    ),
    gone(
        "device_codes",
        false,
        Key::Text("device_hash"),
        "t.principal = w.name",
    ),
    listed_once(gone(
        "approval_failures",
        false,
        Key::Place,
        "(t.principal = w.name or t.inviter = w.name)",
    )),
];

impl Rows {
    /// Reads which rows are due, and in which org and project, and holds nothing.
    fn find(&self) -> String {
        let Rows { table, due, .. } = self;
        let place = if self.of_a_project {
            "t.org, t.project"
        } else {
            "'-', '-'"
        };
        let limit = if self.named_by_others {
            String::new()
        } else {
            format!("limit {FOUND_AT_ONCE}")
        };
        format!(
            "{WHO} select t.{}::text, {place} from {table} t, w where {due} {limit}",
            self.key.column()
        )
    }

    /// Changes the found rows that name them still.
    fn apply(&self) -> Vec<String> {
        let Rows { table, due, .. } = self;
        let project = if self.of_a_project {
            "t.project = $5::text"
        } else {
            "$5::text is not null"
        };
        let here = format!(
            "t.{} = any ($4::text[]::{}) and {project} and {due}",
            self.key.column(),
            self.key.list()
        );
        let delete = format!("{WHO} delete from {table} t using w where {here}");
        let goes = self.goes_if.map(|also| format!("{delete} and {also}"));
        let last = match self.change {
            Some(change) => format!("{WHO} update {table} t set {change} from w where {here}"),
            None => delete,
        };
        goes.into_iter().chain([last]).collect()
    }
}

/// Who is being erased, and the last audit row there was when nothing of theirs
/// could act any more.
struct Person<'a> {
    name: &'a str,
    tombstone: String,
    ended_at: i64,
}

fn new_tombstone() -> Result<String, SyncError> {
    let unique: String = random_bytes::<8>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("erased:{unique}"))
}

/// Holds off what would be done for a person whose erasure is not finished. One
/// that is running may finish while the command tries again.
pub(crate) async fn none_open(tx: &Transaction<'_>, name: &str) -> Result<(), Stop> {
    let found = tx
        .query_opt("select 1 from erasures where principal = $1", &[&name])
        .await
        .map_err(db_err)?;
    match found {
        Some(_) => Err(Stop::Held(format!(
            "the erasure of {name} is not finished: if it does not run any more, run `erase --principal {name}` again first"
        ))),
        None => Ok(()),
    }
}

/// The people whose erasure is not finished.
pub(crate) async fn open(client: &Client) -> Result<Vec<String>, SyncError> {
    let rows = client
        .query("select principal from erasures order by principal", &[])
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Ends every sign-in and every grant of a name by the rows they stand on, those
/// without a limit too, and says whether there was any.
async fn end_access(tx: &Transaction<'_>, name: &str) -> Result<bool, SyncError> {
    let sign_ins = crate::device::end_all_sign_ins(tx, name).await?;
    let grants = crate::tenancy::end_all_grants(tx, name).await?;
    Ok(sign_ins + grants > 0)
}

/// The first step. It ends the person's access and writes down that they are
/// being erased, so that nothing signs them in before the last step. An erasure
/// that stopped half way goes on with its tombstone.
async fn close(admin: &mut Operator<'_>, name: &str, fresh: &str) -> Result<String, Stop> {
    admin
        .step(async |tx: &Transaction<'_>| {
            locks::limit(tx).await?;
            let tombstone = tx
                .query_one(
                    "insert into erasures (principal, tombstone) values ($1, $2) \
                     on conflict (principal) do update set tombstone = erasures.tombstone returning tombstone",
                    &[&name, &fresh],
                )
                .await
                .map_err(db_err)?
                .get(0);
            end_access(tx, name).await?;
            Ok(tombstone)
        })
        .await
}

/// Waits for what the person had in flight and ends what that made. What was made
/// may have acted meanwhile but can make no more, since whatever makes access
/// sees the open erasure, so waiting once more is enough. Says which audit row is
/// then the last.
async fn quiet(admin: &mut Operator<'_>, name: &str) -> Result<i64, Stop> {
    admin.settled(name).await?;
    let made = admin
        .step(async |tx: &Transaction<'_>| {
            locks::limit(tx).await?;
            Ok(end_access(tx, name).await?)
        })
        .await?;
    if made {
        admin.settled(name).await?;
    }
    let last = admin
        .client()
        .await?
        .query_one("select coalesce(max(seq), 0) from audit", &[])
        .await
        .map_err(db_err)?;
    Ok(last.get(0))
}

/// Writes that a project had rows of the person, once for each erasure.
async fn audited(
    tx: &Transaction<'_>,
    (org, project): (&str, &str),
    person: &Person<'_>,
) -> Result<(), SyncError> {
    tx.execute(
        "insert into audit (org, project, actor, action, target, request_id) \
         select $1::text, $2::text, $3::text, 'erase', $4::text, 'operator' \
         where not exists (select 1 from audit where project = $2 and action = 'erase' and target = $4)",
        &[&org, &project, &OPERATOR, &person.tombstone],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Rewrites or deletes the found rows of one project, or of none.
async fn rewrite(
    admin: &mut Operator<'_>,
    rows: &Rows,
    (org, project): (&str, &str),
    person: &Person<'_>,
    found: &[Item],
) -> Result<(), Stop> {
    let apply = rows.apply();
    let what = format!("a row that names {}", person.name);
    admin
        .steps(found, async |tx: &Transaction<'_>, now: &[&str]| {
            let trying = Try::new(tx);
            if rows.under == Under::Turn {
                trying.turn(project).await?;
            }
            if rows.under == Under::Nothing {
                locks::limit(tx).await?;
            } else {
                trying.project(project).await?;
            }
            let since = trying.ready().await?;
            crate::db::set(tx, "napl.erasing", "on").await?;
            for statement in &apply {
                tx.execute(
                    statement,
                    &[
                        &person.name,
                        &person.tombstone,
                        &person.ended_at,
                        &now,
                        &project,
                    ],
                )
                .await
                .map_err(|error| stopped(&what, error))?;
            }
            if rows.of_a_project {
                audited(tx, (org, project), person).await?;
            }
            Ok(Some(Held {
                since,
                fixed: Duration::ZERO,
            }))
        })
        .await?;
    Ok(())
}

type Found = BTreeMap<(String, String), Vec<Item>>;

async fn find(
    admin: &mut Operator<'_>,
    rows: &Rows,
    person: &Person<'_>,
) -> Result<(Found, bool), Stop> {
    let found = admin
        .client()
        .await?
        .query(
            &rows.find(),
            &[&person.name, &person.tombstone, &person.ended_at],
        )
        .await
        .map_err(db_err)?;
    let mut by_project = Found::new();
    for row in &found {
        by_project
            .entry((row.get(1), row.get(2)))
            .or_default()
            .push(Item {
                key: row.get(0),
                weight: ROW,
            });
    }
    let more = !rows.named_by_others && found.len() as i64 == FOUND_AT_ONCE;
    Ok((by_project, more))
}

/// Rewrites the rows that were there when the name was closed. Where others go on
/// naming the person the rows are listed before anything is changed. Everywhere
/// else no row can be added any more, so looking until there is none ends.
async fn rewrite_all(admin: &mut Operator<'_>, person: &Person<'_>) -> Result<(), Stop> {
    let mut listed = Vec::new();
    for rows in &PLACES {
        listed.push(match rows.named_by_others {
            true => Some(find(admin, rows, person).await?),
            false => None,
        });
    }
    for (rows, mut listed) in PLACES.iter().zip(listed) {
        loop {
            let (found, more) = match listed.take() {
                Some(once) => once,
                None => find(admin, rows, person).await?,
            };
            for ((org, project), here) in &found {
                rewrite(admin, rows, (org, project), person, here).await?;
            }
            if !more {
                break;
            }
        }
    }
    Ok(())
}

async fn projects_named(admin: &mut Operator<'_>, person: &Person<'_>) -> Result<usize, Stop> {
    let named: i64 = admin
        .client()
        .await?
        .query_one(
            "select count(*) from audit where action = 'erase' and target = $1 and project <> $2",
            &[&person.tombstone, &NOWHERE],
        )
        .await
        .map_err(db_err)?
        .get(0);
    Ok(usize::try_from(named).unwrap_or_default())
}

/// Writes the rows of a name that is a member. Somebody who was made a member
/// meanwhile is a new person of that name, whom the orgs of those projects know.
async fn remember(tx: &Transaction<'_>, name: &str) -> Result<(), Stop> {
    for statement in [
        "insert into principals (id) select distinct principal from members where principal = $1 \
         on conflict do nothing",
        "insert into org_people (org, principal) select distinct org, principal from members \
         where principal = $1 on conflict do nothing",
    ] {
        tx.execute(statement, &[&name])
            .await
            .map_err(|error| stopped("the name", error))?;
    }
    Ok(())
}

/// The last two steps. The first forgets the name. Whoever was adding a member of
/// that name then may still have seen it known, so the second waits for them,
/// writes what they relied on and forgets that the name was being erased.
/// Whoever adds one later writes it themselves.
async fn forget(admin: &mut Operator<'_>, person: &Person<'_>) -> Result<usize, Stop> {
    let projects = projects_named(admin, person).await?;
    admin
        .step(async |tx: &Transaction<'_>| {
            locks::limit(tx).await?;
            for statement in [
                "delete from approval_failures where principal = $1",
                "delete from principals where id = $1",
            ] {
                tx.execute(statement, &[&person.name])
                    .await
                    .map_err(|error| stopped("the name", error))?;
            }
            remember(tx, person.name).await
        })
        .await?;
    admin.added(person.name).await?;
    admin
        .step(async |tx: &Transaction<'_>| {
            locks::limit(tx).await?;
            let open = tx
                .execute("delete from erasures where principal = $1", &[&person.name])
                .await
                .map_err(db_err)?;
            if open == 0 {
                return Ok(());
            }
            remember(tx, person.name).await?;
            if projects == 0 {
                audited(tx, (NOWHERE, NOWHERE), person).await?;
            }
            Ok(())
        })
        .await?;
    Ok(projects)
}

async fn erase_rows(
    admin: &mut Operator<'_>,
    name: &str,
    tombstone: String,
) -> Result<Erased, Stop> {
    let ended_at = quiet(admin, name).await?;
    let person = Person {
        name,
        tombstone,
        ended_at,
    };
    rewrite_all(admin, &person).await?;
    let projects = forget(admin, &person).await?;
    Ok(Erased {
        tombstone: person.tombstone,
        projects,
    })
}

/// Replaces a person by a tombstone. Their access ends first and for good, in one
/// step; then their rows go in steps that each hold a project for a part of a
/// second. Stopped anywhere, it is run again and finishes. The transaction kept
/// open beside it holds nothing but the one lock of all erasures.
pub async fn erase(db: &Db, name: &str) -> Result<Erased, SyncError> {
    if !principal_ok(name) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let mut first = db.admin().await.map_err(db_err)?;
    let alone = first.transaction().await.map_err(db_err)?;
    locks::own(&alone, Space::Service, ERASURES).await?;
    let mut admin = Operator::new(db).await?;
    let tombstone = close(&mut admin, name, &new_tombstone()?)
        .await
        .map_err(|stop| stop.after_all_tries("erase", "changed nothing"))?;
    let erased = erase_rows(&mut admin, name, tombstone)
        .await
        .map_err(|stop| stop.after_all_tries("erase", LEFT_OPEN))?;
    alone.commit().await.map_err(db_err)?;
    Ok(erased)
}
