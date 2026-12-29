use crate::auth::{principal_ok, random_bytes};
use crate::db::{db_err, Db};
use crate::locks::{self, Space};
use crate::steps::{Operator, Stop, Try, OPERATOR, TRIES};
use crate::wire::{usage, SyncError};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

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
/// in for it, `t` is the table, and no change means that the row goes.
struct Rows {
    table: &'static str,
    under: Under,
    of_a_project: bool,
    due: &'static str,
    change: Option<&'static str>,
}

const WHO: &str = "with w as (select $1::text as name, $2::text as tombstone, \
     '\"' || $1::text || '\"' as quoted, '\"' || $2::text || '\"' as replacement, \
     'principal:' || $1::text || '\"' as approver, 'principal:' || replace($2::text, ':', '-') || '\"' as alias)";

const fn rewritten(
    table: &'static str,
    under: Under,
    due: &'static str,
    change: &'static str,
) -> Rows {
    Rows {
        table,
        under,
        of_a_project: true,
        due,
        change: Some(change),
    }
}

const fn gone(table: &'static str, under: Under, of_a_project: bool, due: &'static str) -> Rows {
    Rows {
        table,
        under,
        of_a_project,
        due,
        change: None,
    }
}

/// Every place that names a person. The memberships come first, so that an
/// approval of theirs counts for nobody while their rows bear two names. Whoever
/// was made a member again where the tombstone is one already leaves only that.
const PLACES: [Rows; 17] = [
    gone(
        "members",
        Under::Project,
        true,
        "t.principal = w.name and exists (select 1 from members o \
         where o.project = t.project and o.principal = w.tombstone)",
    ),
    rewritten(
        "members",
        Under::Project,
        "t.principal = w.name",
        "principal = w.tombstone",
    ),
    gone(
        "invitations",
        Under::Project,
        true,
        "(t.principal = w.name or t.invited_by = w.name)",
    ),
    rewritten(
        "objects",
        Under::Turn,
        "t.uploaded_by = w.name",
        "uploaded_by = w.tombstone",
    ),
    rewritten(
        "decision_uploads",
        Under::Project,
        "t.principal = w.name",
        "principal = w.tombstone",
    ),
    rewritten(
        "decisions",
        Under::Project,
        "(t.declared_principal = w.name or position(w.quoted in t.declared_principal) > 0)",
        "declared_principal = case when t.declared_principal = w.name then w.tombstone \
         else replace(t.declared_principal, w.quoted, w.replacement) end",
    ),
    rewritten(
        "refs",
        Under::Project,
        "t.updated_by = w.name",
        "updated_by = w.tombstone",
    ),
    rewritten(
        "policies",
        Under::Project,
        "(t.updated_by = w.name or position(w.approver in t.document) > 0)",
        "updated_by = case when t.updated_by = w.name then w.tombstone else t.updated_by end, \
         document = replace(t.document, w.approver, w.alias)",
    ),
    rewritten(
        "audit",
        Under::Nothing,
        "(t.actor = w.name \
         or position(w.quoted in coalesce(t.before, '') || coalesce(t.after, '')) > 0 \
         or position(w.approver in coalesce(t.before, '') || coalesce(t.after, '')) > 0)",
        "actor = case when t.actor = w.name then w.tombstone else t.actor end, \
         before = replace(replace(t.before, w.quoted, w.replacement), w.approver, w.alias), \
         after = replace(replace(t.after, w.quoted, w.replacement), w.approver, w.alias)",
    ),
    gone("grants", Under::Nothing, true, "t.root = w.name"),
    gone("prompt_refs", Under::Nothing, true, "t.principal = w.name"),
    gone("sessions", Under::Nothing, false, "t.principal = w.name"),
    gone(
        "refresh_tokens",
        Under::Nothing,
        false,
        "t.principal = w.name",
    ),
    gone("web_links", Under::Nothing, false, "t.principal = w.name"),
    gone(
        "web_sessions",
        Under::Nothing,
        false,
        "t.principal = w.name",
    ),
    gone(
        "device_codes",
        Under::Nothing,
        false,
        "t.principal = w.name",
    ),
    gone(
        "approval_failures",
        Under::Nothing,
        false,
        "(t.principal = w.name or t.inviter = w.name)",
    ),
];

const MEMBERS_AGAIN: &Rows = &PLACES[0];
const MEMBERS: &Rows = &PLACES[1];
const INVITATIONS: &Rows = &PLACES[2];
const AUDIT: &Rows = &PLACES[8];

impl Rows {
    /// Whether the last step looks here again, under the name's lock.
    fn is_looked_at_last(&self) -> bool {
        [MEMBERS, INVITATIONS, AUDIT]
            .iter()
            .any(|rows| rows.table == self.table)
    }

    /// Reads where some of the rows are, and in which org and project, and holds
    /// nothing.
    fn find(&self) -> String {
        let Rows { table, due, .. } = self;
        let place = if self.of_a_project {
            "t.org, t.project"
        } else {
            "'-', '-'"
        };
        format!("{WHO} select t.ctid::text, {place} from {table} t, w where {due} limit {FOUND_AT_ONCE}")
    }

    fn apply(&self, here: &str) -> String {
        let Rows { table, due, .. } = self;
        match self.change {
            Some(change) => {
                format!("{WHO} update {table} t set {change} from w where {here} and {due}")
            }
            None => format!("{WHO} delete from {table} t using w where {here} and {due}"),
        }
    }

    /// Changes the found rows that still are where they were and name them
    /// still. One that moved is found again.
    fn apply_found(&self) -> String {
        self.apply("t.ctid = any ($3::text[]::tid[])")
    }
}

/// Who is being erased, and the last audit row there was when their access ended.
/// Whatever makes them a member after that writes a later one.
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

/// Ends every sign-in and every grant of a name by the rows they stand on, those
/// without a limit too. The transaction owns the name.
async fn end_access(tx: &Transaction<'_>, name: &str) -> Result<(), SyncError> {
    crate::device::end_all_sign_ins(tx, name).await?;
    crate::tenancy::end_all_grants(tx, name).await
}

/// The first step. Under the name's lock it ends the person's access and writes
/// down that they are being erased, so that nothing signs them in before the
/// last step. An erasure that stopped half way goes on with its tombstone.
async fn close<'a>(
    admin: &mut Operator<'_>,
    name: &'a str,
    fresh: &str,
) -> Result<Person<'a>, Stop> {
    admin
        .step(async |tx: &Transaction<'_>| {
            let trying = Try::new(tx);
            trying.name(name).await?;
            trying.ready().await?;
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
            let ended_at = tx
                .query_one("select coalesce(max(seq), 0) from audit", &[])
                .await
                .map_err(db_err)?
                .get(0);
            Ok(Person {
                name,
                tombstone,
                ended_at,
            })
        })
        .await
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

/// Rewrites or deletes one lot of rows of one project, or of none.
async fn rewrite(
    admin: &mut Operator<'_>,
    rows: &Rows,
    (org, project): (&str, &str),
    person: &Person<'_>,
    found: &[String],
) -> Result<(), Stop> {
    let apply = rows.apply_found();
    admin
        .steps(found, async |tx: &Transaction<'_>, now: &[String]| {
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
            tx.execute(&apply, &[&person.name, &person.tombstone, &now])
                .await
                .map_err(db_err)?;
            if rows.of_a_project {
                audited(tx, (org, project), person).await?;
            }
            Ok(Some(since))
        })
        .await?;
    Ok(())
}

async fn find(
    admin: &mut Operator<'_>,
    rows: &Rows,
    person: &Person<'_>,
) -> Result<Vec<(String, (String, String))>, Stop> {
    let found = admin
        .client()
        .await?
        .query(&rows.find(), &[&person.name, &person.tombstone])
        .await
        .map_err(db_err)?;
    Ok(found
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect())
}

/// Goes through every place once and says whether it found anything where the
/// last step does not look again.
async fn pass(admin: &mut Operator<'_>, person: &Person<'_>) -> Result<bool, Stop> {
    let mut any = false;
    for rows in &PLACES {
        loop {
            let found = find(admin, rows, person).await?;
            let more = found.len() as i64 == FOUND_AT_ONCE;
            any |= !found.is_empty() && !rows.is_looked_at_last();
            let mut by_project: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
            for (at, place) in found {
                by_project.entry(place).or_default().push(at);
            }
            for ((org, project), here) in &by_project {
                rewrite(admin, rows, (org, project), person, here).await?;
            }
            if !more {
                break;
            }
        }
    }
    Ok(any)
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

/// The projects that have the person as a member or in an open invitation.
async fn joined(tx: &Transaction<'_>, name: &str) -> Result<Vec<(String, String)>, SyncError> {
    let rows = tx
        .query(
            "select project, org from members where principal = $1 \
             union select project, org from invitations where principal = $1 or invited_by = $1 order by 1",
            &[&name],
        )
        .await
        .map_err(db_err)?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// The last step. Somebody may have made the person a member or invited them
/// since the last look, so it takes the projects where that is so and then the
/// name, rewrites those few rows, and forgets the name itself and that it was
/// being erased.
async fn forget(
    admin: &mut Operator<'_>,
    person: &Person<'_>,
    projects: usize,
) -> Result<(), Stop> {
    admin
        .step(async |tx: &Transaction<'_>| {
            let known = joined(tx, person.name).await?;
            let trying = Try::new(tx);
            for (project, _) in &known {
                trying.project(project).await?;
            }
            trying.name(person.name).await?;
            trying.ready().await?;
            let now = joined(tx, person.name).await?;
            if let Some((project, _)) = now.iter().find(|place| !known.contains(place)) {
                return Err(Stop::Held(format!(
                    "the project {project} just came to name them"
                )));
            }
            crate::db::set(tx, "napl.erasing", "on").await?;
            for rows in [MEMBERS_AGAIN, MEMBERS, INVITATIONS] {
                tx.execute(&rows.apply("true"), &[&person.name, &person.tombstone])
                    .await
                    .map_err(db_err)?;
            }
            tx.execute(
                &AUDIT.apply("t.seq > $3"),
                &[&person.name, &person.tombstone, &person.ended_at],
            )
            .await
            .map_err(db_err)?;
            for (project, org) in &now {
                audited(tx, (org, project), person).await?;
            }
            end_access(tx, person.name).await?;
            for statement in [
                "delete from approval_failures where principal = $1",
                "delete from principals where id = $1",
                "delete from erasures where principal = $1",
            ] {
                tx.execute(statement, &[&person.name])
                    .await
                    .map_err(db_err)?;
            }
            if projects == 0 && now.is_empty() {
                audited(tx, (NOWHERE, NOWHERE), person).await?;
            }
            Ok(())
        })
        .await
}

async fn rewrite_all(admin: &mut Operator<'_>, person: &Person<'_>) -> Result<usize, Stop> {
    for _ in 0..TRIES {
        if !pass(admin, person).await? {
            let projects = projects_named(admin, person).await?;
            forget(admin, person, projects).await?;
            return projects_named(admin, person).await;
        }
    }
    Err(Stop::Held(format!(
        "somebody goes on naming {}",
        person.name
    )))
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
    let person = close(&mut admin, name, &new_tombstone()?)
        .await
        .map_err(|stop| stop.after_all_tries("erase", "changed nothing"))?;
    let projects = rewrite_all(&mut admin, &person)
        .await
        .map_err(|stop| stop.after_all_tries("erase", LEFT_OPEN))?;
    alone.commit().await.map_err(db_err)?;
    Ok(Erased {
        tombstone: person.tombstone,
        projects,
    })
}
