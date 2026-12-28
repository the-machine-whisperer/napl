use crate::db::{db_err, scoped, set, Db};
use crate::envelope::sha256_hex;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub org: String,
    pub actor: String,
    pub role: Role,
}

impl Caller {
    /// A signed-in principal, not a project grant or the anonymous caller of
    /// open mode.
    pub fn is_person(&self) -> bool {
        !self.actor.starts_with("token:") && !(self.org == OPEN_ORG && self.actor == ANONYMOUS)
    }
}

/// A sign-in. One made through an owner's link is limited to that owner's org:
/// `limited_to` goes into everything made from it and no step drops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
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

async fn session_of(tx: &Transaction<'_>, hash: &str) -> Result<Option<Session>, SyncError> {
    let row = tx
        .query_opt(
            "select principal, chain, limited_to from sessions where hash = $1 and expires_at > now()",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    Ok(row.map(|row| Session {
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
    })
}

/// The session's membership of a project. One outside the org of a limited
/// sign-in does not exist for it.
pub async fn member_of(
    tx: &Transaction<'_>,
    session: &Session,
    project: &str,
) -> Result<Option<Caller>, SyncError> {
    set(tx, "app.principal", &session.principal).await?;
    let row = tx
        .query_opt(
            "select org, role from members where project = $1 and principal = $2 \
             and ($3::text is null or org = $3)",
            &[&project, &session.principal, &session.limited_to],
        )
        .await
        .map_err(db_err)?;
    Ok(row.and_then(|row| {
        Some(Caller {
            org: row.get(0),
            actor: session.principal.clone(),
            role: Role::parse(row.get(1))?,
        })
    }))
}

pub async fn member_caller(db: &Db, session: &Session, project: &str) -> Result<Caller, SyncError> {
    if !project_name_ok(project) {
        return Err(project_absent());
    }
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, "").await?;
    let found = member_of(&tx, session, project).await?;
    tx.commit().await.map_err(db_err)?;
    found.ok_or_else(project_absent)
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
            "select project, org, role from grants where hash = $1 and (expires_at is null or expires_at > now())",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    row.map(|row| {
        Ok(Grant {
            project: row.get(0),
            caller: Caller {
                org: row.get(1),
                actor: format!("token:{}", &hash[..8]),
                role: Role::parse(row.get(2)).ok_or_else(unauthenticated)?,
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
    member.ok_or_else(project_absent)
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
