use crate::auth::{member_of, mint_token, project_name_ok, token_hash, Session};
use crate::db::{db_err, Db};
use crate::device::{chain_live, hold_principal, lock_principal};
use crate::wire::{project_absent, slow_down, SyncError};
use axum::http::{HeaderMap, Uri};
use std::ops::DerefMut;
use tokio_postgres::Transaction;

pub const LINK_SECONDS: i64 = 300;
pub const SESSION_SECONDS: i64 = 8 * 3600;
const LIVE_LINKS: i64 = 10;
const SECURE_NAME: &str = "__Host-napl_web";
const LOOPBACK_NAME: &str = "napl_web";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitation {
    pub principal: String,
    pub project: Option<String>,
}

pub struct Redeemed {
    pub token: String,
    pub project: Option<String>,
}

pub async fn mint(db: &Db, session: &Session, project: Option<&str>) -> Result<String, SyncError> {
    let token = mint_token()?;
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    tx.execute(
        "select pg_advisory_xact_lock(hashtext($1))",
        &[&format!("web-link:{}", session.principal)],
    )
    .await
    .map_err(db_err)?;
    if let Some(project) = project {
        if !project_name_ok(project) {
            return Err(project_absent());
        }
        member_of(&tx, session, project).await?;
    }
    let live: i64 = tx
        .query_one(
            "select count(*) from web_links where principal = $1 \
             and limited_to is not distinct from $2 and expires_at > now()",
            &[&session.principal, &session.limited_to],
        )
        .await
        .map_err(db_err)?
        .get(0);
    if live >= LIVE_LINKS {
        return Err(slow_down(429));
    }
    tx.execute(
        "insert into web_links (hash, principal, chain, project, limited_to, expires_at) \
         values ($1, $2, $3, $4, $5, now() + make_interval(secs => $6::float8))",
        &[
            &token_hash(&token),
            &session.principal,
            &session.chain,
            &project,
            &session.limited_to,
            &(LINK_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(token)
}

pub async fn invitation(db: &Db, token: &str) -> Result<Option<Invitation>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let row = tx
        .query_opt(
            "select principal, chain, project from web_links where hash = $1 and expires_at > now()",
            &[&token_hash(token)],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let live = chain_live(&tx, row.get(1)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(live.then(|| Invitation {
        principal: row.get(0),
        project: row.get(2),
    }))
}

async fn redeem_in(tx: &Transaction<'_>, hash: &str) -> Result<Option<Redeemed>, SyncError> {
    let owner: Option<String> = tx
        .query_opt("select principal from web_links where hash = $1", &[&hash])
        .await
        .map_err(db_err)?
        .map(|row| row.get(0));
    let Some(principal) = owner else {
        return Ok(None);
    };
    let known = hold_principal(tx, &principal).await?;
    let row = tx
        .query_opt(
            "delete from web_links where hash = $1 and expires_at > now() returning chain, project, limited_to",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let chain: String = row.get(0);
    let limited_to: Option<String> = row.get(2);
    if !known || !chain_live(tx, &chain).await? {
        return Ok(None);
    }
    let token = mint_token()?;
    tx.execute(
        "insert into web_sessions (hash, principal, chain, limited_to, expires_at) \
         values ($1, $2, $3, $4, now() + make_interval(secs => $5::float8))",
        &[
            &token_hash(&token),
            &principal,
            &chain,
            &limited_to,
            &(SESSION_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(Some(Redeemed {
        token,
        project: row.get(1),
    }))
}

pub async fn redeem(db: &Db, token: &str) -> Result<Option<Redeemed>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let redeemed = redeem_in(&tx, &token_hash(token)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(redeemed)
}

pub async fn current(db: &Db, token: &str) -> Result<Option<Session>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let hash = token_hash(token);
    let row = tx
        .query_opt(
            "select principal, chain, limited_to from web_sessions where hash = $1 and expires_at > now()",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let session = Session {
        hash,
        principal: row.get(0),
        chain: row.get(1),
        limited_to: row.get(2),
    };
    let live = chain_live(&tx, &session.chain).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(live.then_some(session))
}

/// Signs the browser out, under the lock that ending any sign-in takes, so that
/// nothing it had sent before acts afterwards.
pub async fn end(db: &Db, token: &str) -> Result<(), SyncError> {
    let hash = token_hash(token);
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let owner = tx
        .query_opt(
            "select principal from web_sessions where hash = $1",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    if let Some(row) = owner {
        lock_principal(&tx, row.get(0)).await?;
    }
    tx.execute("delete from web_sessions where hash = $1", &[&hash])
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)
}

fn loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

pub fn secure(public_url: &str) -> bool {
    let Ok(uri) = public_url.parse::<Uri>() else {
        return true;
    };
    uri.scheme_str() == Some("https") || !uri.host().is_some_and(loopback)
}

fn cookie_name(secure: bool) -> &'static str {
    if secure {
        SECURE_NAME
    } else {
        LOOPBACK_NAME
    }
}

fn attributes(secure: bool, seconds: i64) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{secure}")
}

pub fn set_cookie(secure: bool, token: &str) -> String {
    format!(
        "{}={token}; {}",
        cookie_name(secure),
        attributes(secure, SESSION_SECONDS)
    )
}

pub fn clear_cookie(secure: bool) -> String {
    format!("{}=; {}", cookie_name(secure), attributes(secure, 0))
}

pub fn cookie(headers: &HeaderMap, secure: bool) -> Option<&str> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(name, value)| {
            (name == cookie_name(secure) && !value.is_empty()).then_some(value)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookie_is_secure_off_loopback_and_only_its_own_name_is_read() {
        for plain in [
            "http://127.0.0.1:8787",
            "http://localhost:8787",
            "http://[::1]:8787",
        ] {
            assert!(!secure(plain), "{plain}");
        }
        for guarded in ["https://127.0.0.1", "http://napl.example.org", "not a url"] {
            assert!(secure(guarded), "{guarded}");
        }
        assert!(set_cookie(true, "t").starts_with("__Host-napl_web=t; "));
        assert!(set_cookie(true, "t").ends_with("; Secure"));
        assert!(set_cookie(false, "t").contains("HttpOnly; SameSite=Lax"));
        assert!(!set_cookie(false, "t").contains("Secure"));
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            "a=1; napl_web=abc; other=2".parse().expect("header"),
        );
        assert_eq!(cookie(&headers, false), Some("abc"));
        assert_eq!(cookie(&headers, true), None);
    }
}
