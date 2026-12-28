use crate::auth::{mint_token, principal_ok, random_bytes, token_hash, Session};
use crate::db::{db_err, Db};
use crate::wire::{
    access_denied, authorization_pending, expired_token, slow_down, unauthenticated, usage,
    SyncError,
};
use axum::http::HeaderMap;
use serde_json::{json, Value};
use std::ops::DerefMut;
use tokio_postgres::Transaction;

pub const ACCESS_SECONDS: i64 = 3600;
pub const REFRESH_SECONDS: i64 = 30 * 24 * 3600;
pub const DEVICE_SECONDS: i64 = 600;
pub const POLL_SECONDS: i64 = 5;
pub const CLIENT_NAME: &str = "napl-sync";
const USER_CODE_ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";
const USER_CODE_LENGTH: usize = 8;
const GUESS_LIMIT: i64 = 5;
const GUESS_WINDOW: &str = "10 minutes";
const LIVE_CODES_PER_SOURCE: i64 = 20;
const LIVE_CODES: i64 = 10_000;
const DEVICE_LOCK: &str = "device-codes";

pub fn new_user_code() -> Result<String, SyncError> {
    let mut code = String::new();
    while code.len() < USER_CODE_LENGTH {
        for byte in random_bytes::<16>()? {
            if usize::from(byte) < USER_CODE_ALPHABET.len() * 12 && code.len() < USER_CODE_LENGTH {
                code.push(char::from(
                    USER_CODE_ALPHABET[usize::from(byte) % USER_CODE_ALPHABET.len()],
                ));
            }
        }
    }
    Ok(code)
}

pub fn display_user_code(code: &str) -> String {
    format!("{}-{}", &code[..4], &code[4..])
}

pub fn normalize_user_code(text: &str) -> Option<String> {
    let code: String = text
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == USER_CODE_LENGTH && code.bytes().all(|byte| USER_CODE_ALPHABET.contains(&byte)))
        .then_some(code)
}

async fn serialize(tx: &Transaction<'_>, key: &str) -> Result<(), SyncError> {
    tx.execute("select pg_advisory_xact_lock(hashtext($1))", &[&key])
        .await
        .map_err(db_err)?;
    Ok(())
}

pub async fn start(db: &Db, public_url: &str, source: &str) -> Result<Value, SyncError> {
    let device_code = mint_token()?;
    let user_code = new_user_code()?;
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    serialize(&tx, DEVICE_LOCK).await?;
    let live = tx
        .query_one(
            "select count(*), count(*) filter (where source = $1) from device_codes where expires_at > now()",
            &[&source],
        )
        .await
        .map_err(db_err)?;
    if live.get::<_, i64>(0) >= LIVE_CODES || live.get::<_, i64>(1) >= LIVE_CODES_PER_SOURCE {
        return Err(slow_down(429));
    }
    tx.execute(
        "insert into device_codes (device_hash, user_hash, source, expires_at) \
         values ($1, $2, $3, now() + make_interval(secs => $4::float8))",
        &[
            &token_hash(&device_code),
            &token_hash(&user_code),
            &source,
            &(DEVICE_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(json!({
        "deviceCode": device_code,
        "userCode": display_user_code(&user_code),
        "verificationUri": format!("{}/app/approve", public_url.trim_end_matches('/')),
        "interval": POLL_SECONDS,
        "expiresIn": DEVICE_SECONDS,
    }))
}

pub async fn hold_principal(tx: &Transaction<'_>, principal: &str) -> Result<bool, SyncError> {
    let held = tx
        .query_opt(
            "select 1 from principals where id = $1 for key share",
            &[&principal],
        )
        .await
        .map_err(db_err)?;
    Ok(held.is_some())
}

async fn issue(tx: &Transaction<'_>, principal: &str, chain: &str) -> Result<Value, SyncError> {
    let access = mint_token()?;
    let refresh = mint_token()?;
    tx.execute(
        "insert into sessions (hash, principal, chain, expires_at) \
         values ($1, $2, $3, now() + make_interval(secs => $4::float8))",
        &[
            &token_hash(&access),
            &principal,
            &chain,
            &(ACCESS_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "insert into refresh_tokens (hash, principal, chain, expires_at) \
         values ($1, $2, $3, now() + make_interval(secs => $4::float8))",
        &[
            &token_hash(&refresh),
            &principal,
            &chain,
            &(REFRESH_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(json!({
        "accessToken": access,
        "refreshToken": refresh,
        "expiresIn": ACCESS_SECONDS,
        "principal": principal,
    }))
}

async fn poll_in(
    tx: &Transaction<'_>,
    device_hash: &str,
) -> Result<Result<Value, SyncError>, SyncError> {
    let approver: Option<String> = tx
        .query_opt(
            "select principal from device_codes where device_hash = $1",
            &[&device_hash],
        )
        .await
        .map_err(db_err)?
        .and_then(|row| row.get(0));
    let known = match &approver {
        Some(principal) => hold_principal(tx, principal).await?,
        None => false,
    };
    let row = tx
        .query_opt(
            "select consumed or expires_at <= now(), \
             last_poll_at is not null and now() - last_poll_at < make_interval(secs => $2::float8) \
             from device_codes where device_hash = $1 for update",
            &[&device_hash, &(POLL_SECONDS as f64)],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(Err(expired_token()));
    };
    if row.get(0) {
        return Ok(Err(expired_token()));
    }
    tx.execute(
        "update device_codes set last_poll_at = now() where device_hash = $1",
        &[&device_hash],
    )
    .await
    .map_err(db_err)?;
    if row.get(1) {
        return Ok(Err(slow_down(400)));
    }
    let Some(principal) = approver else {
        return Ok(Err(authorization_pending()));
    };
    if !known {
        return Ok(Err(access_denied()));
    }
    tx.execute(
        "update device_codes set consumed = true where device_hash = $1",
        &[&device_hash],
    )
    .await
    .map_err(db_err)?;
    let chain = mint_token()?;
    issue(tx, &principal, &chain).await.map(Ok)
}

pub async fn poll(db: &Db, device_code: &str) -> Result<Value, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let outcome = poll_in(&tx, &token_hash(device_code)).await?;
    tx.commit().await.map_err(db_err)?;
    outcome
}

async fn revoke_chain(tx: &Transaction<'_>, chain: &str) -> Result<(), SyncError> {
    tx.execute("delete from sessions where chain = $1", &[&chain])
        .await
        .map_err(db_err)?;
    tx.execute("delete from refresh_tokens where chain = $1", &[&chain])
        .await
        .map_err(db_err)?;
    Ok(())
}

async fn refresh_in(
    tx: &Transaction<'_>,
    hash: &str,
) -> Result<Result<Value, SyncError>, SyncError> {
    let owner: Option<String> = tx
        .query_opt(
            "select principal from refresh_tokens where hash = $1",
            &[&hash],
        )
        .await
        .map_err(db_err)?
        .map(|row| row.get(0));
    let Some(principal) = owner else {
        return Ok(Err(unauthenticated()));
    };
    let known = hold_principal(tx, &principal).await?;
    let row = tx
        .query_opt(
            "select chain, used, expires_at <= now() from refresh_tokens where hash = $1 for update",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(Err(unauthenticated()));
    };
    let chain: String = row.get(0);
    if row.get(1) {
        revoke_chain(tx, &chain).await?;
        return Ok(Err(unauthenticated()));
    }
    if row.get(2) || !known {
        return Ok(Err(unauthenticated()));
    }
    tx.execute(
        "update refresh_tokens set used = true where hash = $1",
        &[&hash],
    )
    .await
    .map_err(db_err)?;
    issue(tx, &principal, &chain).await.map(Ok)
}

pub async fn refresh(db: &Db, refresh_token: &str) -> Result<Value, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let outcome = refresh_in(&tx, &token_hash(refresh_token)).await?;
    tx.commit().await.map_err(db_err)?;
    outcome
}

pub async fn end_sign_ins(tx: &Transaction<'_>, principal: &str) -> Result<(), SyncError> {
    for statement in [
        "delete from device_codes where principal = $1",
        "delete from refresh_tokens where principal = $1",
        "delete from sessions where principal = $1",
        "delete from web_links where principal = $1",
        "delete from web_sessions where principal = $1",
    ] {
        tx.execute(statement, &[&principal]).await.map_err(db_err)?;
    }
    Ok(())
}

pub async fn revoke(db: &Db, session: &Session) -> Result<(), SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    revoke_chain(&tx, &session.chain).await?;
    tx.commit().await.map_err(db_err)
}

async fn claim(tx: &Transaction<'_>, user_code: &str, principal: &str) -> Result<bool, SyncError> {
    let changed = tx
        .execute(
            "update device_codes set principal = $2 where user_hash = $1 and principal is null \
             and not consumed and expires_at > now()",
            &[&token_hash(user_code), &principal],
        )
        .await
        .map_err(db_err)?;
    Ok(changed == 1)
}

pub(crate) async fn approve_in(
    tx: &Transaction<'_>,
    user_code: &str,
    principal: &str,
) -> Result<Result<(), SyncError>, SyncError> {
    serialize(tx, principal).await?;
    let recent: i64 = tx
        .query_one(
            &format!(
                "select count(*) from approval_failures where principal = $1 and at > now() - interval '{GUESS_WINDOW}'"
            ),
            &[&principal],
        )
        .await
        .map_err(db_err)?
        .get(0);
    if recent >= GUESS_LIMIT {
        return Ok(Err(slow_down(429)));
    }
    let matched = match normalize_user_code(user_code) {
        Some(code) => claim(tx, &code, principal).await?,
        None => false,
    };
    if matched {
        return Ok(Ok(()));
    }
    tx.execute(
        "insert into approval_failures (principal) values ($1)",
        &[&principal],
    )
    .await
    .map_err(db_err)?;
    Ok(Err(expired_token()))
}

pub async fn approve(db: &Db, approver: &Session, user_code: &str) -> Result<(), SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let outcome = approve_in(&tx, user_code, &approver.principal).await?;
    tx.commit().await.map_err(db_err)?;
    outcome
}

pub async fn approve_operator(db: &Db, user_code: &str, principal: &str) -> Result<(), SyncError> {
    if !principal_ok(principal) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let mut client = db.admin().await.map_err(db_err)?;
    let tx = client.transaction().await.map_err(db_err)?;
    tx.execute(
        "insert into principals (id) values ($1) on conflict do nothing",
        &[&principal],
    )
    .await
    .map_err(db_err)?;
    let code = normalize_user_code(user_code).ok_or_else(expired_token)?;
    if !claim(&tx, &code, principal).await? {
        return Err(expired_token());
    }
    tx.commit().await.map_err(db_err)
}

/// Who a bearer token is: a project grant is its actor with its one project, a
/// session is its principal with every membership.
pub async fn whoami(db: &Db, headers: &HeaderMap) -> Result<Value, SyncError> {
    if let Some(grant) = crate::auth::grant(db, headers).await? {
        return Ok(json!({
            "principal": grant.caller.actor,
            "projects": [{"project": grant.project, "role": grant.caller.role.as_str()}],
        }));
    }
    let session = crate::auth::session(db, headers).await?;
    me(db, &session).await
}

pub async fn me(db: &Db, session: &Session) -> Result<Value, SyncError> {
    let mut conn = db.conn().await?;
    let tx = crate::db::scoped(&mut conn, "").await?;
    crate::db::set(&tx, "app.principal", &session.principal).await?;
    let rows = tx
        .query(
            "select project, role from members where principal = $1 order by project",
            &[&session.principal],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let projects: Vec<Value> = rows
        .iter()
        .map(|row| json!({"project": row.get::<_, String>(0), "role": row.get::<_, String>(1)}))
        .collect();
    Ok(json!({"principal": session.principal, "projects": projects}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_code_is_eight_consonants_and_normalizes_back() {
        for _ in 0..50 {
            let code = new_user_code().expect("randomness");
            assert_eq!(code.len(), 8);
            assert_eq!(
                normalize_user_code(&display_user_code(&code).to_lowercase()),
                Some(code)
            );
        }
        assert_eq!(normalize_user_code("AAAA-BBBB"), None);
        assert_eq!(normalize_user_code("BCDF"), None);
    }
}
