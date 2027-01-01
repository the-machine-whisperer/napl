use crate::db::{db_err, scoped, set, Db};
use crate::envelope::sha256_hex;
use crate::locks;
use crate::wire::{project_absent, unauthenticated, SyncError};
use axum::http::HeaderMap;
use std::collections::HashSet;
use std::sync::Mutex;
use tokio_postgres::Transaction;

const PROJECT_MAX: usize = 128;
const PRINCIPAL_MAX: usize = 128;
const TOKEN_BYTES: usize = 32;
pub const OPEN_ORG: &str = "open";
pub const ANONYMOUS: &str = "anonymous";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Open,
    Token,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Contributor,
    Reviewer,
    Ci,
}

impl Role {
    pub fn parse(text: &str) -> Option<Role> {
        match text {
            "owner" => Some(Role::Owner),
            "contributor" => Some(Role::Contributor),
            "reviewer" => Some(Role::Reviewer),
            "ci" => Some(Role::Ci),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Contributor => "contributor",
            Role::Reviewer => "reviewer",
            Role::Ci => "ci",
        }
    }

    pub fn moves_refs(self) -> bool {
        self != Role::Reviewer
    }
}

#[derive(Default)]
pub struct OpenProjects(Mutex<HashSet<String>>);

impl OpenProjects {
    fn knows(&self, project: &str) -> bool {
        self.0.lock().is_ok_and(|known| known.contains(project))
    }

    fn remember(&self, project: &str) {
        if let Ok(mut known) = self.0.lock() {
            known.insert(project.to_string());
        }
    }
}

/// What a caller was let in with, by its hash, so that a write can ask again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    Anonymous,
    Session(String),
    /// Its root is the principal the grant goes back to, over however many
    /// grants in between, or a name of the operator's for that project.
    Grant {
        hash: String,
        root: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub org: String,
    pub actor: String,
    pub role: Role,
    pub credential: Credential,
    /// The org the sign-in is limited to, or that of a grant.
    pub limit: Option<String>,
}

/// The key under which a name's turns, places and connections are kept. A name
/// is one across the server and nobody has checked who holds it, so what comes
/// with a sign-in limited to an org, or with a grant of one, is kept apart from
/// the same name anywhere else. A sign-in without a limit has a key of its own.
/// Neither a name nor an org holds a space, so no two keys are written alike.
pub(crate) fn counted_for(name: &str, limit: Option<&str>) -> String {
    match limit {
        Some(org) => format!("{name} {org}"),
        None => name.to_string(),
    }
}

impl Caller {
    /// Whose doing a request is: the person, or the root of a token.
    pub(crate) fn root(&self) -> &str {
        match &self.credential {
            Credential::Grant { root, .. } => root,
            _ => &self.actor,
        }
    }

    pub(crate) fn counted_for(&self) -> String {
        counted_for(self.root(), self.limit.as_deref())
    }

    /// A signed-in principal, not a project grant or the anonymous caller of
    /// open mode.
    pub fn is_person(&self) -> bool {
        matches!(self.credential, Credential::Session(_))
    }
}

/// A sign-in. One made through an owner's link is limited to that owner's org:
/// `limited_to` goes into everything made from it and no step drops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub hash: String,
    pub principal: String,
    pub chain: String,
    pub limited_to: Option<String>,
}

impl Session {
    pub fn reaches(&self, org: &str) -> bool {
        self.limited_to.as_deref().is_none_or(|limit| limit == org)
    }
}

fn name_ok(name: &str, max: usize, extra: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'-')
                || extra.contains(&byte)
        })
}

pub fn project_name_ok(project: &str) -> bool {
    name_ok(project, PROJECT_MAX, b"")
}

pub fn principal_ok(principal: &str) -> bool {
    name_ok(principal, PRINCIPAL_MAX, b"@")
}

pub fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N], SyncError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| crate::wire::unavailable(format!("no randomness: {error}")))?;
    Ok(bytes)
}

pub fn mint_token() -> Result<String, SyncError> {
    Ok(random_bytes::<TOKEN_BYTES>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

/// Whether what a row `t` was made from still stands: its chain has a live
/// refresh token and nobody ended it, nor the standing it was made on. An ending
/// deletes one of the two rows and neither ever comes back, so it reaches
/// whatever hangs on them without touching it.
pub(crate) const STANDS: &str =
    "exists (select 1 from chains c join standings s on s.id = c.standing \
     where c.chain = t.chain and c.expires_at > now())";

async fn session_of(tx: &Transaction<'_>, hash: &str) -> Result<Option<Session>, SyncError> {
    let row = tx
        .query_opt(
            &format!(
                "select principal, chain, limited_to from sessions t \
                 where hash = $1 and expires_at > now() and {STANDS}"
            ),
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    Ok(row.map(|row| Session {
        hash: hash.to_string(),
        principal: row.get(0),
        chain: row.get(1),
        limited_to: row.get(2),
    }))
}

pub async fn session(db: &Db, headers: &HeaderMap) -> Result<Session, SyncError> {
    let hash = token_hash(bearer(headers).ok_or_else(unauthenticated)?);
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, "").await?;
    let found = session_of(&tx, &hash).await?;
    tx.commit().await.map_err(db_err)?;
    found.ok_or_else(unauthenticated)
}

async fn ensure_open_project(db: &Db, project: &str) -> Result<(), SyncError> {
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, OPEN_ORG).await?;
    tx.execute(
        "insert into orgs (org) values ($1) on conflict do nothing",
        &[&OPEN_ORG],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "insert into projects (id, org) values ($1, $2) on conflict (id) do nothing",
        &[&project, &OPEN_ORG],
    )
    .await
    .map_err(db_err)?;
    let visible = tx
        .query_opt("select 1 from projects where id = $1", &[&project])
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    visible.map(|_| ()).ok_or_else(project_absent)
}

async fn open_caller(db: &Db, known: &OpenProjects, project: &str) -> Result<Caller, SyncError> {
    if !known.knows(project) {
        ensure_open_project(db, project).await?;
        known.remember(project);
    }
    Ok(Caller {
        org: OPEN_ORG.to_string(),
        actor: ANONYMOUS.to_string(),
        role: Role::Owner,
        credential: Credential::Anonymous,
        limit: None,
    })
}

/// Every live sign-in, a client's or a browser's.
fn sign_ins() -> String {
    format!(
        "(select hash, principal, limited_to from sessions t where expires_at > now() and {STANDS} \
         union all select hash, principal, limited_to from web_sessions t where expires_at > now() and {STANDS})"
    )
}

pub(crate) async fn signed_in_still(
    tx: &Transaction<'_>,
    session: &Session,
) -> Result<bool, SyncError> {
    let found = tx
        .query_opt(
            &format!("select 1 from {} s where s.hash = $1", sign_ins()),
            &[&session.hash],
        )
        .await
        .map_err(db_err)?;
    Ok(found.is_some())
}

/// The sign-in and its membership of a project, read in one statement, so that
/// a sign-in that ended is never paired with a membership given later. A
/// project outside the org of a limited sign-in does not exist for it.
async fn standing(
    tx: &Transaction<'_>,
    hash: &str,
    project: &str,
) -> Result<Option<(String, Role)>, SyncError> {
    let row = tx
        .query_opt(
            &format!(
                "select m.org, m.role from {} s left join members m on m.principal = s.principal \
                 and m.project = $2 and (s.limited_to is null or s.limited_to = m.org) where s.hash = $1",
                sign_ins()
            ),
            &[&hash, &project],
        )
        .await
        .map_err(db_err)?
        .ok_or_else(unauthenticated)?;
    let org: Option<String> = row.get(0);
    let role: Option<String> = row.get(1);
    Ok(org.zip(role.as_deref().and_then(Role::parse)))
}

pub async fn member_of(
    tx: &Transaction<'_>,
    session: &Session,
    project: &str,
) -> Result<Caller, SyncError> {
    set(tx, "app.principal", &session.principal).await?;
    let (org, role) = standing(tx, &session.hash, project)
        .await?
        .ok_or_else(project_absent)?;
    Ok(Caller {
        org,
        actor: session.principal.clone(),
        role,
        credential: Credential::Session(session.hash.clone()),
        limit: session.limited_to.clone(),
    })
}

/// Every project the sign-in sees, with the role in it, read with the sign-in
/// in one statement.
pub(crate) async fn places(
    tx: &Transaction<'_>,
    session: &Session,
) -> Result<Vec<(String, String)>, SyncError> {
    set(tx, "app.principal", &session.principal).await?;
    let rows = tx
        .query(
            &format!(
                "select m.project, m.role from {} s left join members m on m.principal = s.principal \
                 and (s.limited_to is null or s.limited_to = m.org) where s.hash = $1 order by m.project",
                sign_ins()
            ),
            &[&session.hash],
        )
        .await
        .map_err(db_err)?;
    if rows.is_empty() {
        return Err(unauthenticated());
    }
    Ok(rows
        .iter()
        .filter_map(|row| row.get::<_, Option<String>>(0).zip(row.get(1)))
        .collect())
}

/// The grants nobody ended: an ending deletes the standing they were minted on,
/// or the branch of a token they were made with.
pub(crate) const GRANTS: &str = "grants g join grant_standings s on s.id = g.standing \
     and cardinality(g.lineage) = (select count(*) from grant_branches b where b.id = any(g.lineage))";

async fn grant_role(
    tx: &Transaction<'_>,
    hash: &str,
    project: &str,
) -> Result<Option<Role>, SyncError> {
    let row = tx
        .query_opt(
            &format!(
                "select g.role from {GRANTS} where g.hash = $1 and g.project = $2 \
                 and (g.expires_at is null or g.expires_at > now())"
            ),
            &[&hash, &project],
        )
        .await
        .map_err(db_err)?;
    Ok(row.and_then(|row| Role::parse(row.get(0))))
}

/// Asks, inside the transaction of a write, whether what the caller came with
/// lives and gives a role that is enough, and returns the role it gives now. On
/// its own it refuses early; `still` decides.
pub(crate) async fn ask(
    tx: &Transaction<'_>,
    who: &Caller,
    project: &str,
    enough: impl Fn(Role) -> bool,
) -> Result<Role, SyncError> {
    let role = match &who.credential {
        Credential::Anonymous => Some(who.role),
        Credential::Session(hash) => standing(tx, hash, project).await?.map(|(_, role)| role),
        Credential::Grant { hash, .. } => grant_role(tx, hash, project).await?,
    };
    role.filter(|role| enough(*role))
        .ok_or_else(unauthenticated)
}

/// Goes into the name of whoever calls and asks again, so an ending that has
/// answered is seen, and one that commits later waits until this transaction is
/// over. The name of a grant is that of its root, so that ending a person ends
/// the grants that go back to them in one step. A write that may take long asks
/// here last, right before it commits, so that no ending waits for more than
/// that.
pub(crate) async fn still(
    tx: &Transaction<'_>,
    who: &Caller,
    project: &str,
    enough: impl Fn(Role) -> bool,
) -> Result<Role, SyncError> {
    match &who.credential {
        Credential::Anonymous => {}
        Credential::Session(_) => locks::enter(tx, &who.actor).await?,
        Credential::Grant { root, .. } => locks::enter(tx, root).await?,
    }
    ask(tx, who, project, enough).await
}

pub async fn member_caller(db: &Db, session: &Session, project: &str) -> Result<Caller, SyncError> {
    if !project_name_ok(project) {
        return Err(project_absent());
    }
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, "").await?;
    let found = member_of(&tx, session, project).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(found)
}

/// A live project grant: its org and project, and who it calls as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub project: String,
    pub caller: Caller,
}

async fn grant_of(tx: &Transaction<'_>, hash: &str) -> Result<Option<Grant>, SyncError> {
    set(tx, "app.token_hash", hash).await?;
    let row = tx
        .query_opt(
            &format!(
                "select g.project, g.org, g.role, g.root from {GRANTS} \
                 where g.hash = $1 and (g.expires_at is null or g.expires_at > now())"
            ),
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    row.map(|row| {
        let org: String = row.get(1);
        Ok(Grant {
            project: row.get(0),
            caller: Caller {
                limit: Some(org.clone()),
                org,
                actor: format!("token:{}", &hash[..8]),
                role: Role::parse(row.get(2)).ok_or_else(unauthenticated)?,
                credential: Credential::Grant {
                    hash: hash.to_string(),
                    root: row.get(3),
                },
            },
        })
    })
    .transpose()
}

pub async fn grant(db: &Db, headers: &HeaderMap) -> Result<Option<Grant>, SyncError> {
    let hash = token_hash(bearer(headers).ok_or_else(unauthenticated)?);
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, "").await?;
    let found = grant_of(&tx, &hash).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(found)
}

async fn token_caller(db: &Db, headers: &HeaderMap, project: &str) -> Result<Caller, SyncError> {
    let hash = token_hash(bearer(headers).ok_or_else(unauthenticated)?);
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, "").await?;
    if let Some(grant) = grant_of(&tx, &hash).await? {
        tx.commit().await.map_err(db_err)?;
        if grant.project != project {
            return Err(project_absent());
        }
        return Ok(grant.caller);
    }
    let session = session_of(&tx, &hash).await?.ok_or_else(unauthenticated)?;
    let member = member_of(&tx, &session, project).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(member)
}

pub async fn caller(
    db: &Db,
    mode: AuthMode,
    known: &OpenProjects,
    headers: &HeaderMap,
    project: &str,
) -> Result<Caller, SyncError> {
    if !project_name_ok(project) {
        return Err(project_absent());
    }
    match mode {
        AuthMode::Open => open_caller(db, known, project).await,
        AuthMode::Token => token_caller(db, headers, project).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_principal_names_follow_their_grammars() {
        assert!(project_name_ok("rig-p1"));
        assert!(!project_name_ok(""));
        assert!(!project_name_ok("a/b"));
        assert!(!project_name_ok(&"a".repeat(129)));
        assert!(principal_ok("lead@example.org"));
        assert!(!principal_ok("token:abc"));
        assert!(!principal_ok("erased:abc"));
    }

    #[test]
    fn a_minted_token_is_64_hex_and_hashes_deterministically() {
        let token = mint_token().expect("randomness");
        assert_eq!(token.len(), 64);
        assert_eq!(token_hash(&token), token_hash(&token));
        assert_ne!(token_hash(&token), token);
    }

    #[test]
    fn the_bearer_header_is_parsed_case_insensitively() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "bearer abc".parse().expect("header"));
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert("authorization", "Basic abc".parse().expect("header"));
        assert_eq!(bearer(&headers), None);
    }
}
