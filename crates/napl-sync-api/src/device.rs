use crate::auth::{mint_token, principal_ok, random_bytes, signed_in_still, token_hash, Session};
use crate::db::{db_err, Conn, Db};
use crate::locks::{self, Ended, Space};
use crate::steps::Operator;
use crate::wire::{
    access_denied, authorization_pending, ended_but, expired_token, slow_down, unauthenticated,
    usage, SyncError,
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
const INVITER_GUESS_LIMIT: i64 = 20;
const GUESS_WINDOW: &str = "10 minutes";
const LIVE_CODES_PER_SOURCE: i64 = 20;
const LIVE_CODES: i64 = 10_000;
const DEVICE_LOCK: &str = "device-codes";
pub(crate) const KEPT_USED: i64 = 100;
const TRIMMED_AT_ONCE: i64 = 100;
const STANDING: &str =
    "select id from standings where principal = $1::text and limited_to is not distinct from $2::text";
const UNCLAIMED: &str = "principal is null and not consumed and expires_at > now()";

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

pub async fn start(db: &Db, public_url: &str, source: &str) -> Result<Value, SyncError> {
    let device_code = mint_token()?;
    let user_code = new_user_code()?;
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    locks::own(&tx, Space::Service, DEVICE_LOCK).await?;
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

/// What a new sign-in stands on.
#[derive(Clone, Copy)]
pub(crate) enum Footing<'a> {
    /// What the chain of the approving sign-in stands on, so that the new one
    /// ends with it and an approval in flight makes nothing that outlives it.
    Of(&'a str),
    /// The standing of the name and the limit, which is made when there is none.
    New,
}

/// The number of what a sign-in of a principal is to stand on, or nothing, which
/// signs nobody in, when that is gone or the person is being erased. The number of one that was ended
/// never comes back. A standing that is there is read and not locked, so that
/// nothing keeps an ending from deleting it.
async fn stand(
    tx: &Transaction<'_>,
    principal: &str,
    limited_to: Option<&str>,
    footing: Footing<'_>,
) -> Result<Option<i64>, SyncError> {
    if let Footing::Of(chain) = footing {
        let row = tx
            .query_opt(
                "select s.id from chains c join standings s on s.id = c.standing where c.chain = $1",
                &[&chain],
            )
            .await
            .map_err(db_err)?;
        return Ok(row.map(|row| row.get(0)));
    }
    for statement in [
        STANDING,
        "insert into standings (principal, limited_to) select $1::text, $2::text \
         where not exists (select 1 from erasures where principal = $1::text) \
         on conflict (principal, limited_to) do nothing returning id",
        STANDING,
    ] {
        let row = tx
            .query_opt(statement, &[&principal, &limited_to])
            .await
            .map_err(db_err)?;
        if let Some(row) = row {
            return Ok(Some(row.get(0)));
        }
    }
    Ok(None)
}

/// What the next pair of tokens is made from. `turn` counts the pairs.
struct Chain {
    principal: String,
    chain: String,
    limited_to: Option<String>,
    turn: i64,
}

async fn issue(tx: &Transaction<'_>, from: &Chain) -> Result<Value, SyncError> {
    let Chain {
        principal,
        chain,
        limited_to,
        turn,
    } = from;
    let access = mint_token()?;
    let refresh = mint_token()?;
    tx.execute(
        "insert into sessions (hash, principal, chain, limited_to, expires_at) \
         values ($1, $2, $3, $4, now() + make_interval(secs => $5::float8))",
        &[
            &token_hash(&access),
            principal,
            chain,
            limited_to,
            &(ACCESS_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    tx.execute(
        "insert into refresh_tokens (hash, principal, chain, limited_to, turn, expires_at) \
         values ($1, $2, $3, $4, $5, now() + make_interval(secs => $6::float8))",
        &[
            &token_hash(&refresh),
            principal,
            chain,
            limited_to,
            turn,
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
        Some(principal) => {
            locks::enter(tx, principal).await?;
            locks::is_principal(tx, principal).await?
        }
        None => false,
    };
    let row = tx
        .query_opt(
            "select d.consumed or d.expires_at <= now() \
             or (d.principal is not null and not exists (select 1 from standings s where s.id = d.standing)), \
             d.last_poll_at is not null and now() - d.last_poll_at < make_interval(secs => $2::float8), \
             d.limited_to, d.standing from device_codes d where d.device_hash = $1 for update of d",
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
    let from = Chain {
        principal,
        chain: mint_token()?,
        limited_to: row.get(2),
        turn: 1,
    };
    tx.execute(
        "insert into chains (chain, standing, turn, expires_at) \
         values ($1, $2, $3, now() + make_interval(secs => $4::float8))",
        &[
            &from.chain,
            &row.get::<_, Option<i64>>(3),
            &from.turn,
            &(REFRESH_SECONDS as f64),
        ],
    )
    .await
    .map_err(db_err)?;
    issue(tx, &from).await.map(Ok)
}

pub async fn poll(db: &Db, device_code: &str) -> Result<Value, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let outcome = poll_in(&tx, &token_hash(device_code)).await?;
    tx.commit().await.map_err(db_err)?;
    outcome
}

/// Ends a chain by the one row that everything made from it asks for.
async fn end_chain(tx: &Transaction<'_>, chain: &str) -> Result<(), SyncError> {
    tx.execute("delete from chains where chain = $1", &[&chain])
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Moves a chain on by one pair of tokens, if it is still at the turn the token
/// was made in, and forgets the used refresh tokens that are too old to be known.
async fn next_turn(tx: &Transaction<'_>, chain: &str, turn: i64) -> Result<Option<i64>, SyncError> {
    let moved = tx
        .query_opt(
            "update chains set turn = turn + 1, expires_at = now() + make_interval(secs => $2::float8) \
             where chain = $1 and turn = $3 returning turn",
            &[&chain, &(REFRESH_SECONDS as f64), &turn],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = moved else {
        return Ok(None);
    };
    let turn: i64 = row.get(0);
    tx.execute(
        "delete from refresh_tokens where hash = any (array( \
         select hash from refresh_tokens where chain = $1 and turn < $2 order by turn limit $3))",
        &[&chain, &(turn - KEPT_USED), &TRIMMED_AT_ONCE],
    )
    .await
    .map_err(db_err)?;
    Ok(Some(turn))
}

/// What a refresh token was good for.
enum Refreshed {
    Tokens(Value),
    Refused,
    /// It was used before, which ended the chain of this principal.
    Reused(String),
}

/// Judges the token without a lock, so that sending old ones keeps nobody from
/// ending the chain. Of two that come with one token at once the later finds the
/// chain moved on, which is a reuse.
/// Presents a refresh token. One whose chain has ended is refused before it is in
/// a name, so that sending it over and over gives no ending anything to wait for.
async fn refresh_in(tx: &Transaction<'_>, hash: &str) -> Result<Refreshed, SyncError> {
    let owner: Option<String> = tx
        .query_opt(
            "select r.principal from refresh_tokens r join chains c on c.chain = r.chain where r.hash = $1",
            &[&hash],
        )
        .await
        .map_err(db_err)?
        .map(|row| row.get(0));
    let Some(principal) = owner else {
        return Ok(Refreshed::Refused);
    };
    locks::enter(tx, &principal).await?;
    let known = locks::is_principal(tx, &principal).await?;
    let row = tx
        .query_opt(
            "select r.chain, r.used, r.expires_at <= now(), r.limited_to, c.turn - r.turn, c.turn from refresh_tokens r \
             join chains c on c.chain = r.chain join standings s on s.id = c.standing where r.hash = $1",
            &[&hash],
        )
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(Refreshed::Refused);
    };
    let chain: String = row.get(0);
    let used: bool = row.get(1);
    let expired: bool = row.get(2);
    if used && row.get::<_, i64>(4) > KEPT_USED || !used && (expired || !known) {
        return Ok(Refreshed::Refused);
    }
    let moved = match used {
        true => None,
        false => next_turn(tx, &chain, row.get(5)).await?,
    };
    let Some(turn) = moved else {
        end_chain(tx, &chain).await?;
        return Ok(Refreshed::Reused(principal));
    };
    tx.execute(
        "update refresh_tokens set used = true where hash = $1",
        &[&hash],
    )
    .await
    .map_err(db_err)?;
    let from = Chain {
        principal,
        chain,
        limited_to: row.get(3),
        turn,
    };
    issue(tx, &from).await.map(Refreshed::Tokens)
}

/// Makes the next pair of tokens. A reuse is an ending: it answers when what the
/// chain had in flight is over.
pub async fn refresh(db: &Db, refresh_token: &str) -> Result<Value, SyncError> {
    let (conn, outcome) = present(db, refresh_token).await?;
    match outcome {
        Refreshed::Tokens(tokens) => Ok(tokens),
        Refreshed::Refused => Err(unauthenticated()),
        Refreshed::Reused(principal) => {
            locks::settled(&conn, &principal).await.map_err(ended_but)?;
            Err(unauthenticated())
        }
    }
}

/// Ends the chain of a refresh token that is known to be used. The answer is that
/// of a refresh, which is a refusal.
pub(crate) async fn reuse(db: &Db, refresh_token: &str) -> Result<(), SyncError> {
    let (conn, outcome) = locks::first_part(present(db, refresh_token)).await?;
    if let Refreshed::Reused(principal) = outcome {
        locks::settled(&conn, &principal).await.map_err(ended_but)?;
    }
    Err(unauthenticated())
}

async fn present(db: &Db, refresh_token: &str) -> Result<(Conn, Refreshed), SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let outcome = refresh_in(&tx, &token_hash(refresh_token)).await?;
    tx.commit().await.map_err(db_err)?;
    Ok((conn, outcome))
}

/// Ends the sign-ins of a principal that are limited to one org, by the one row
/// they all stand on.
pub(crate) async fn end_sign_ins(
    tx: &Transaction<'_>,
    principal: &str,
    org: &str,
) -> Result<(), SyncError> {
    tx.execute(
        "delete from standings where principal = $1 and limited_to = $2",
        &[&principal, &org],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Ends every sign-in of a principal, those without a limit too, and says how
/// many standings there were.
pub(crate) async fn end_all_sign_ins(
    tx: &Transaction<'_>,
    principal: &str,
) -> Result<u64, SyncError> {
    tx.execute("delete from standings where principal = $1", &[&principal])
        .await
        .map_err(db_err)
}

/// The first part of a sign-out.
pub(crate) async fn revoke(db: &Db, principal: &str, chain: &str) -> Result<Ended<()>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    end_chain(&tx, chain).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Ended {
        answer: (),
        conn,
        name: Some(principal.to_string()),
    })
}

/// Makes a name known. A row that is there is not locked, so nobody waits for
/// somebody else who names the same person.
pub(crate) async fn know(tx: &Transaction<'_>, principal: &str) -> Result<(), SyncError> {
    tx.execute(
        "insert into principals (id) values ($1) on conflict do nothing",
        &[&principal],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Signs a code in as a principal, unless they are being erased. The transaction
/// is in the principal's name.
async fn claim(
    tx: &Transaction<'_>,
    user_code: &str,
    principal: &str,
    limited_to: Option<&str>,
    footing: Footing<'_>,
) -> Result<bool, SyncError> {
    let hash = token_hash(user_code);
    let changed = tx
        .execute(
            &format!(
                "update device_codes set principal = $2, limited_to = $3 where user_hash = $1 and {UNCLAIMED} \
                 and not exists (select 1 from erasures where erasures.principal = $2)"
            ),
            &[&hash, &principal, &limited_to],
        )
        .await
        .map_err(db_err)?;
    if changed == 1 {
        know(tx, principal).await?;
        let standing = stand(tx, principal, limited_to, footing).await?;
        tx.execute(
            "update device_codes set standing = $2 where user_hash = $1",
            &[&hash, &standing],
        )
        .await
        .map_err(db_err)?;
    }
    Ok(changed == 1)
}

/// A code typed for a principal, and what the sign-in it makes is worth. Wrong
/// ones count per name and limit, so one org cannot block a name for another.
/// On an owner's link they count against the inviter and the org of the link
/// too, so that inventing names buys no further guesses.
pub(crate) struct Typed<'a> {
    pub code: &'a str,
    pub principal: &'a str,
    pub limited_to: Option<&'a str>,
    pub inviter: Option<&'a str>,
    pub footing: Footing<'a>,
}

/// Whether too many wrong codes were typed to take another one.
async fn guessed_out(tx: &Transaction<'_>, typed: &Typed<'_>) -> Result<bool, SyncError> {
    let recent = tx
        .query_one(
            &format!(
                "select count(*) filter (where principal = $1), count(*) filter (where inviter = $2) from approval_failures \
                 where (principal = $1 or inviter = $2) and limited_to is not distinct from $3 \
                 and at > now() - interval '{GUESS_WINDOW}'"
            ),
            &[&typed.principal, &typed.inviter, &typed.limited_to],
        )
        .await
        .map_err(db_err)?;
    Ok(recent.get::<_, i64>(0) >= GUESS_LIMIT || recent.get::<_, i64>(1) >= INVITER_GUESS_LIMIT)
}

/// Takes the counts of wrong codes one at a time, the name's first.
async fn count_guesses(tx: &Transaction<'_>, typed: &Typed<'_>) -> Result<bool, SyncError> {
    let org = typed.limited_to.unwrap_or_default();
    let name = format!("{org}:{}", typed.principal);
    locks::own(tx, Space::WrongCodes, &name).await?;
    if let Some(inviter) = typed.inviter {
        locks::own(tx, Space::InviterCodes, &format!("{org}:{inviter}")).await?;
    }
    guessed_out(tx, typed).await
}

/// Whether the code would sign a terminal in, asked before the transaction goes
/// into the name, so that typing anything else is nothing an ending waits for.
pub(crate) async fn would_approve(
    tx: &Transaction<'_>,
    typed: &Typed<'_>,
) -> Result<bool, SyncError> {
    let Some(code) = normalize_user_code(typed.code) else {
        return Ok(false);
    };
    let open = tx
        .query_opt(
            &format!("select 1 from device_codes where user_hash = $1 and {UNCLAIMED}"),
            &[&token_hash(&code)],
        )
        .await
        .map_err(db_err)?;
    Ok(open.is_some() && !guessed_out(tx, typed).await?)
}

/// Refuses a code that would not sign in, and counts it unless that many were
/// counted already.
pub(crate) async fn refuse_code(
    tx: &Transaction<'_>,
    typed: &Typed<'_>,
) -> Result<SyncError, SyncError> {
    if count_guesses(tx, typed).await? {
        return Ok(slow_down(429));
    }
    wrong_code(tx, typed).await
}

/// The transaction is in the principal's name.
pub(crate) async fn approve_in(
    tx: &Transaction<'_>,
    typed: &Typed<'_>,
) -> Result<Result<(), SyncError>, SyncError> {
    if count_guesses(tx, typed).await? {
        return Ok(Err(slow_down(429)));
    }
    let matched = match normalize_user_code(typed.code) {
        Some(code) => claim(tx, &code, typed.principal, typed.limited_to, typed.footing).await?,
        None => false,
    };
    if matched {
        return Ok(Ok(()));
    }
    wrong_code(tx, typed).await.map(Err)
}

async fn wrong_code(tx: &Transaction<'_>, typed: &Typed<'_>) -> Result<SyncError, SyncError> {
    tx.execute(
        "insert into approval_failures (principal, inviter, limited_to) values ($1, $2, $3)",
        &[&typed.principal, &typed.inviter, &typed.limited_to],
    )
    .await
    .map_err(db_err)?;
    Ok(expired_token())
}

/// Signs a terminal in with what the approver's own sign-in reaches and stands
/// on. The sign-in is looked at again in the approver's name, which only a code
/// that would sign in goes into, so no ending waits for wrong ones.
pub async fn approve(db: &Db, approver: &Session, user_code: &str) -> Result<(), SyncError> {
    let mut conn = db.conn().await?;
    let tx = conn.deref_mut().transaction().await.map_err(db_err)?;
    let typed = Typed {
        code: user_code,
        principal: &approver.principal,
        limited_to: approver.limited_to.as_deref(),
        inviter: None,
        footing: Footing::Of(&approver.chain),
    };
    if !would_approve(&tx, &typed).await? {
        if !signed_in_still(&tx, approver).await? {
            return Err(unauthenticated());
        }
        let refused = refuse_code(&tx, &typed).await?;
        tx.commit().await.map_err(db_err)?;
        return Err(refused);
    }
    locks::enter(&tx, &approver.principal).await?;
    if !locks::is_principal(&tx, &approver.principal).await?
        || !signed_in_still(&tx, approver).await?
    {
        return Err(unauthenticated());
    }
    let outcome = approve_in(&tx, &typed).await?;
    tx.commit().await.map_err(db_err)?;
    outcome
}

pub async fn approve_operator(db: &Db, user_code: &str, principal: &str) -> Result<(), SyncError> {
    if !principal_ok(principal) {
        return Err(usage("a principal is 1 to 128 letters, digits and . _ @ -"));
    }
    let code = normalize_user_code(user_code).ok_or_else(expired_token)?;
    let signed_in = Operator::new(db)
        .await?
        .step(async |tx: &Transaction<'_>| {
            locks::enter(tx, principal).await?;
            crate::erasure::none_open(tx, principal).await?;
            Ok(claim(tx, &code, principal, None, Footing::New).await?)
        })
        .await
        .map_err(|stop| stop.after_all_tries("approve", "changed nothing"))?;
    if signed_in {
        Ok(())
    } else {
        Err(expired_token())
    }
}

/// Who a bearer token is: a project grant is its actor with its one project, a
/// session is its principal with every membership the sign-in reaches.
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
    let places = crate::auth::places(&tx, session).await?;
    tx.commit().await.map_err(db_err)?;
    let projects: Vec<Value> = places
        .iter()
        .map(|(project, role)| json!({"project": project, "role": role}))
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
