use crate::auth::{ask, caller, project_name_ok, still, AuthMode, Caller, OpenProjects, Role};
use crate::cas::{cas, names_only_as_code, remove_code, CasContext, CasRequest};
use crate::collect::remove_unindexed;
use crate::db::{db_err, scoped, set, Db, EventRow};
use crate::endings::{Asker, Came, Endings};
use crate::envelope::{
    inspect, policy_members_known, reads_as_prompt, swap_members_known, Inspected,
};
use crate::hold::{self, Access, Hold, DEFAULT_QUOTA_BYTES};
use crate::listener::Peer;
use crate::locks;
use crate::merge::MergeQueue;
use crate::query::QueryConfig;
use crate::refname::{parse_ref, RefKind};
use crate::rescan::{blocking_rules, refuse_secrets};
use crate::s3::{ObjectStore, Stored};
use crate::wire::{
    batch_too_large, body_timeout, code_not_syncable, draft_not_syncable, forbidden, is_hash,
    is_request_id, object_absent, parse_batch, project_absent, ref_name_invalid, ref_server_owned,
    reset_not_allowed, resource_limit, secret_detected, unauthenticated, unavailable,
    unsupported_version, usage, Part, SyncError, BODY_SECONDS, CAS_MEMBERS, EVENT_LIMIT_MAX,
    MAX_BATCH_BYTES, MAX_BATCH_OBJECTS, MAX_NAMES, MAX_OBJECT_BYTES, REASON_MAX,
    WAIT_DEFAULT_SECONDS, WAIT_MAX_SECONDS,
};
use crate::{device, invitation, query, records, tenancy, web};
use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode, Uri};
use axum::Router;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::io::Write as _;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinHandle};

const JSON_BODY_LIMIT: usize = 4 * 1024 * 1024;
/// A body that is read before the caller is known, or that holds a few fields.
const SHORT_BODY_LIMIT: usize = 16 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The refusals of an upload that only an object of a never-sent class gets.
const NEVER_SENT: [&str; 5] = [
    "kind-not-syncable",
    "member-not-syncable",
    "code-not-syncable",
    "draft-not-syncable",
    "secret-detected",
];
const QUERY_SLOTS: usize = 4;
/// How many requests of connections that crowd a full server are under way at
/// once before their caller is let in or they are answered. Each of thousands
/// otherwise has one, and everybody else's request waits behind all of them at
/// every step.
const CROWDING_AT_ONCE: usize = 64;
/// How long after its body has come a batch still begins an object. The client
/// gives a batch a minute and two seconds for each object, and sends the rest
/// of one again. It is told to do so at once: it waits a minute in all for a
/// whole push, and nothing here needs the time.
const BATCH_BEGINS_FOR: Duration = Duration::from_secs(60);
/// How many uploads go on at once whose client has hung up, which bounds what a
/// crowd that does so leaves at work.
const OUTLIVING: usize = 64;
const HEALTH_PROJECT: &str = "_health";

pub struct Settings {
    pub mode: AuthMode,
    pub public_url: String,
    pub client_address_header: Option<String>,
    pub query: QueryConfig,
}

pub struct App {
    pub db: Db,
    pub store: ObjectStore,
    pub settings: Settings,
    pub merges: MergeQueue,
    pub query_slots: Semaphore,
    crowding: Arc<Semaphore>,
    outliving: Arc<Semaphore>,
    pub(crate) endings: Endings,
    /// The object bytes a project may hold when the operator set none for it.
    pub project_quota_bytes: i64,
    open_projects: OpenProjects,
    minted: AtomicU64,
}

impl App {
    pub fn new(db: Db, store: ObjectStore, settings: Settings) -> App {
        let merges = MergeQueue::start(db.clone(), store.clone());
        let endings = Endings::start(&db);
        App {
            db,
            store,
            settings,
            merges,
            query_slots: Semaphore::new(QUERY_SLOTS),
            crowding: Arc::new(Semaphore::new(CROWDING_AT_ONCE)),
            outliving: Arc::new(Semaphore::new(OUTLIVING)),
            endings,
            project_quota_bytes: DEFAULT_QUOTA_BYTES,
            open_projects: OpenProjects::default(),
            minted: AtomicU64::new(0),
        }
    }

    /// Opens the connections of endings before the first request comes.
    pub async fn ready_for_endings(&self) -> Result<(), String> {
        self.endings.ready().await
    }

    fn mint_request_id(&self) -> String {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let mut random = [0u8; 10];
        if getrandom::fill(&mut random).is_err() {
            random = [0u8; 10];
        }
        random[0] ^= (self.minted.fetch_add(1, Ordering::Relaxed) & 0xff) as u8;
        let mut value: u128 = millis & ((1u128 << 48) - 1);
        for byte in random {
            value = (value << 8) | u128::from(byte);
        }
        let encoded: String = (0..26)
            .rev()
            .map(|index| char::from(CROCKFORD[((value >> (index * 5)) & 31) as usize]))
            .collect();
        format!("srv-{encoded}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Health,
    Ready,
    OpenApi,
    Device,
    DeviceToken,
    Refresh,
    Revoke,
    Approve,
    Me,
    WebLink,
    Missing,
    ObjectPut(String),
    ObjectBatch,
    ObjectGet(String),
    Refs,
    RefGet(String),
    RefCas(String),
    Events,
    Tokens,
    Members,
    Member(String),
    Policy,
    PolicySet,
    MemberRemove(String),
    Invitations,
    Query,
}

impl Route {
    fn template(&self) -> &'static str {
        match self {
            Route::Health => "/healthz",
            Route::Ready => "/readyz",
            Route::OpenApi => "/openapi.json",
            Route::Device => "/v1/auth/device",
            Route::DeviceToken => "/v1/auth/token",
            Route::Refresh => "/v1/auth/refresh",
            Route::Revoke => "/v1/auth/revoke",
            Route::Approve => "/v1/auth/device/approve",
            Route::Me => "/v1/auth/me",
            Route::WebLink => "/v1/auth/web-links",
            Route::Missing => "/v1/p/{project}/objects:missing",
            Route::ObjectPut(_) | Route::ObjectGet(_) => "/v1/p/{project}/objects/{sha256}",
            Route::ObjectBatch => "/v1/p/{project}/objects",
            Route::Refs => "/v1/p/{project}/refs",
            Route::RefGet(_) => "/v1/p/{project}/refs/{ref}",
            Route::RefCas(_) => "/v1/p/{project}/refs/{ref}:cas",
            Route::Events => "/v1/p/{project}/events",
            Route::Tokens => "/v1/p/{project}/tokens",
            Route::Members => "/v1/p/{project}/members",
            Route::Member(_) | Route::MemberRemove(_) => "/v1/p/{project}/members/{principal}",
            Route::Policy | Route::PolicySet => "/v1/p/{project}/policy",
            Route::Invitations => "/v1/p/{project}/invitations",
            Route::Query => "/v1/p/{project}/q",
        }
    }
}

const GLOBAL_ROUTES: [(&str, &str, Route); 10] = [
    ("GET", "/healthz", Route::Health),
    ("GET", "/readyz", Route::Ready),
    ("GET", "/openapi.json", Route::OpenApi),
    ("POST", "/v1/auth/device", Route::Device),
    ("POST", "/v1/auth/token", Route::DeviceToken),
    ("POST", "/v1/auth/refresh", Route::Refresh),
    ("POST", "/v1/auth/revoke", Route::Revoke),
    ("POST", "/v1/auth/device/approve", Route::Approve),
    ("GET", "/v1/auth/me", Route::Me),
    ("POST", "/v1/auth/web-links", Route::WebLink),
];

fn parse_global_route(method: &Method, path: &str) -> Option<Route> {
    GLOBAL_ROUTES
        .iter()
        .find(|(name, known, _)| *name == method.as_str() && *known == path)
        .map(|(_, _, route)| route.clone())
}

#[derive(Clone, Copy)]
struct ProjectRoute {
    method: &'static str,
    pattern: &'static str,
    access: Access,
    build: fn(&str) -> Route,
}

const fn project_route(
    method: &'static str,
    pattern: &'static str,
    access: Access,
    build: fn(&str) -> Route,
) -> ProjectRoute {
    ProjectRoute {
        method,
        pattern,
        access,
        build,
    }
}

/// The routes below `/v1/p/{project}`. A route exists only as a row here, and a
/// row says how it answers while the operator holds the project.
const PROJECT_ROUTES: [ProjectRoute; 16] = [
    project_route("POST", "objects:missing", Access::Read, |_| Route::Missing),
    project_route("POST", "objects", Access::Write, |_| Route::ObjectBatch),
    project_route("PUT", "objects/*", Access::Write, |name| {
        Route::ObjectPut(name.to_string())
    }),
    project_route("GET", "objects/*", Access::Read, |name| {
        Route::ObjectGet(name.to_string())
    }),
    project_route("GET", "refs", Access::Read, |_| Route::Refs),
    project_route("POST", "refs/*:cas", Access::Write, |name| {
        Route::RefCas(name.to_string())
    }),
    project_route("GET", "refs/*", Access::Read, |name| {
        Route::RefGet(name.to_string())
    }),
    project_route("GET", "events", Access::Read, |_| Route::Events),
    project_route("POST", "tokens", Access::Write, |_| Route::Tokens),
    project_route("GET", "members", Access::Read, |_| Route::Members),
    project_route("PUT", "members/*", Access::Write, |name| {
        Route::Member(percent_decode(name))
    }),
    project_route("DELETE", "members/*", Access::Read, |name| {
        Route::MemberRemove(percent_decode(name))
    }),
    project_route("POST", "invitations", Access::Write, |_| Route::Invitations),
    project_route("GET", "policy", Access::Read, |_| Route::Policy),
    project_route("PUT", "policy", Access::Write, |_| Route::PolicySet),
    project_route("GET", "q", Access::Read, |_| Route::Query),
];

/// Every route there is, pages included, by method and template.
pub fn route_table() -> Vec<(&'static str, &'static str, Access)> {
    let global = GLOBAL_ROUTES
        .iter()
        .map(|(method, path, _)| (*method, *path, Access::Open));
    let project = PROJECT_ROUTES.iter().map(|route| {
        let template = (route.build)("").template();
        (route.method, template, route.access)
    });
    global.chain(project).chain(web::PAGES).collect()
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let decoded = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match decoded {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn captured<'a>(pattern: &str, rest: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        None => (pattern == rest).then_some(""),
        Some((head, tail)) => rest.strip_prefix(head)?.strip_suffix(tail),
    }
}

/// The first pattern that fits the path decides which rows the method picks
/// from, so `refs/x:cas` is never read as a ref of that name.
fn matched<'a>(method: &Method, rest: &'a str) -> Option<(ProjectRoute, &'a str)> {
    let (pattern, name) = PROJECT_ROUTES
        .iter()
        .find_map(|route| captured(route.pattern, rest).map(|name| (route.pattern, name)))?;
    PROJECT_ROUTES
        .iter()
        .find(|route| route.pattern == pattern && route.method == method.as_str())
        .map(|route| (*route, name))
}

#[cfg(test)]
fn parse_route(method: &Method, rest: &str) -> Option<Route> {
    matched(method, rest).map(|(route, name)| (route.build)(name))
}

fn json_response(status: u16, body: &Value, request_id: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert("x-request-id", value);
    }
    response
}

fn bytes_response(content: &'static str, bytes: Vec<u8>, request_id: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static(content));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert("x-request-id", value);
    }
    response
}

fn empty_response(request_id: &str) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

fn error_response(error: &SyncError, request_id: &str) -> Response<Body> {
    let mut response = json_response(error.status, &error.body(), request_id);
    if let Some(seconds) = error.extra.get("retryAfterSeconds").and_then(Value::as_u64) {
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from(seconds));
    }
    response
}

fn parse_body(bytes: &[u8]) -> Result<Map<String, Value>, SyncError> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(object)) => check_version(object),
        Ok(_) => Err(usage("the body is not a JSON object")),
        Err(error) => Err(usage(format!("malformed JSON: {error}"))),
    }
}

fn check_version(object: Map<String, Value>) -> Result<Map<String, Value>, SyncError> {
    match object.get("v") {
        None => Ok(object),
        Some(Value::Number(number)) if number.as_u64() == Some(1) => Ok(object),
        Some(_) => Err(unsupported_version()),
    }
}

fn reject_unknown(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), SyncError> {
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(usage(format!("unknown field `{key}`"))),
        None => Ok(()),
    }
}

fn hash_value(value: &Value, field: &str) -> Result<String, SyncError> {
    match value.as_str() {
        Some(text) if is_hash(text) => Ok(text.to_string()),
        _ => Err(usage(format!("`{field}` holds a 64 hex hash"))),
    }
}

fn nullable_hash(object: &Map<String, Value>, field: &str) -> Result<Option<String>, SyncError> {
    match object.get(field) {
        Some(Value::Null) => Ok(None),
        Some(value) => hash_value(value, field).map(Some),
        None => Err(usage(format!("`{field}` is required"))),
    }
}

fn hash_list(
    object: &Map<String, Value>,
    field: &str,
    required: bool,
) -> Result<Vec<String>, SyncError> {
    match object.get(field) {
        None if required => Err(usage(format!("`{field}` is required"))),
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(|item| hash_value(item, field)).collect(),
        Some(_) => Err(usage(format!("`{field}` is an array of hashes"))),
    }
}

fn parse_cas(bytes: &[u8]) -> Result<CasRequest, SyncError> {
    let object = parse_body(bytes)?;
    reject_unknown(&object, &CAS_MEMBERS)?;
    let reason = match object.get("reason") {
        None => None,
        Some(Value::String(text)) if text.chars().count() <= REASON_MAX => Some(text.clone()),
        Some(_) => return Err(usage("`reason` is a string of at most 200 characters")),
    };
    let reset = match object.get("reset") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(usage("`reset` is a boolean")),
    };
    Ok(CasRequest {
        expected: nullable_hash(&object, "expected")?,
        next: nullable_hash(&object, "next")?,
        closure: hash_list(&object, "closure", true)?,
        promised: hash_list(&object, "promised", false)?,
        decisions: hash_list(&object, "decisions", false)?,
        reason,
        reset,
        records: object.get("records").map(records::parse).transpose()?,
    })
}

fn parse_missing(bytes: &[u8]) -> Result<Vec<String>, SyncError> {
    let object = parse_body(bytes)?;
    reject_unknown(&object, &["v", "names"])?;
    let names = hash_list(&object, "names", true)?;
    if names.is_empty() || names.len() > MAX_NAMES {
        return Err(usage(format!("`names` holds 1 to {MAX_NAMES} hashes")));
    }
    Ok(names)
}

struct EventsQuery {
    after: i64,
    wait: u64,
    limit: i64,
}

fn parse_events_query(query: Option<&str>) -> Result<EventsQuery, SyncError> {
    let mut parsed = EventsQuery {
        after: 0,
        wait: WAIT_DEFAULT_SECONDS,
        limit: EVENT_LIMIT_MAX,
    };
    for pair in query
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let number: i64 = value
            .parse()
            .map_err(|_| usage(format!("query parameter `{key}` is not an integer")))?;
        match key {
            "after" if number >= 0 => parsed.after = number,
            "wait" if (0..=WAIT_MAX_SECONDS as i64).contains(&number) => {
                parsed.wait = number as u64
            }
            "limit" if (1..=EVENT_LIMIT_MAX).contains(&number) => parsed.limit = number,
            _ => return Err(usage(format!("bad query parameter `{key}={value}`"))),
        }
    }
    Ok(parsed)
}

pub(crate) async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, SyncError> {
    let arriving = to_bytes(body, limit);
    match tokio::time::timeout(Duration::from_secs(BODY_SECONDS), arriving).await {
        Ok(Ok(bytes)) => Ok(bytes.to_vec()),
        Ok(Err(_)) => Err(resource_limit(limit + 1)),
        Err(_) => Err(body_timeout()),
    }
}

async fn objects_missing(
    app: &App,
    who: &Caller,
    project: &str,
    body: Body,
) -> Result<(u16, Value), SyncError> {
    let names = parse_missing(&read_body(body, JSON_BODY_LIMIT).await?)?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let rows = tx
        .query(
            "select hash from objects where project = $1 and hash = any($2)",
            &[&project, &names],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let stored: std::collections::HashSet<String> = rows.iter().map(|row| row.get(0)).collect();
    let missing: Vec<&String> = names
        .iter()
        .filter(|name| !stored.contains(*name))
        .collect();
    Ok((200, json!({"v": 1, "missing": missing})))
}

/// Writes the one row of a refused request of a never-sent class, with the size
/// of what was refused. A code blob that is stored goes in the same step, and its
/// bytes right after it. It runs on a task of its own, which holds no body, so a
/// client that hangs up stops none of it.
async fn record_ingress(
    app: &App,
    who: &Caller,
    project: &str,
    refused: &SyncError,
    names: &[String],
    sent: usize,
    request_id: &str,
) -> Result<(), SyncError> {
    let (db, store, who) = (app.db.clone(), app.store.clone(), who.clone());
    let (project, refused, names) = (project.to_string(), refused.clone(), names.to_vec());
    let request_id = request_id.to_string();
    let written = tokio::spawn(async move {
        let mut conn = db.conn().await?;
        let tx = scoped(&mut conn, &who.org).await?;
        still(&tx, &who, &project, |_| true).await?;
        let gone = if refused.outcome == "code-not-syncable" {
            remove_code(&tx, &project, &names).await?
        } else {
            Vec::new()
        };
        let target = format!(
            "{}:{}",
            refused.outcome,
            names.first().map(String::as_str).unwrap_or("")
        );
        let size = refused
            .refused_size
            .unwrap_or_else(|| u64::try_from(sent).unwrap_or(u64::MAX))
            .to_string();
        tx.execute(
            "insert into audit (org, project, actor, action, target, after, request_id) \
             values ($1, $2, 'server', 'ingress.refused', $3, $4, $5)",
            &[&who.org, &project, &target, &size, &request_id],
        )
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        for name in gone {
            let tx = scoped(&mut conn, &who.org).await?;
            if let Err(left) = remove_unindexed(tx, &store, &who.org, &project, &name).await {
                eprintln!(
                    "bytes without a row stay in the bucket until gc: {}",
                    left.outcome
                );
            }
        }
        Ok(())
    });
    written
        .await
        .map_err(|error| unavailable(format!("the counting task failed: {error}")))?
}

struct Upload {
    project: String,
    name: String,
    inspected: Inspected,
    size: usize,
    request_id: String,
    relayed: bool,
    /// Whether the bytes are refused when a tree names them as code and nothing
    /// names them otherwise.
    may_be_code: bool,
}

/// What settling an upload needs, owned, so that its task outlives the request.
struct Sink {
    db: Db,
    store: ObjectStore,
    default_quota: i64,
}

async fn record_decision(
    tx: &tokio_postgres::Transaction<'_>,
    who: &Caller,
    upload: &Upload,
) -> Result<(), SyncError> {
    let Some(decision) = upload
        .inspected
        .decision
        .as_ref()
        .filter(|_| !upload.relayed)
    else {
        return Ok(());
    };
    let added = tx
        .execute(
            "insert into decision_uploads (org, project, hash, principal) values ($1, $2, $3, $4) \
             on conflict do nothing",
            &[&who.org, &upload.project, &upload.name, &who.actor],
        )
        .await
        .map_err(db_err)?;
    if added == 0 {
        return Ok(());
    }
    let target = format!("{}:{}", decision.subject_kind, decision.subject_id);
    tx.execute(
        "insert into audit (org, project, actor, action, target, after, request_id) \
         values ($1, $2, $3, 'decision', $4, $5, $6)",
        &[
            &who.org,
            &upload.project,
            &who.actor,
            &target,
            &upload.name,
            &upload.request_id,
        ],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

impl Upload {
    fn open_to(&self, role: Role) -> bool {
        role != Role::Reviewer || self.inspected.kind.as_wire() == "decision"
    }
}

async fn refuse_code(
    tx: &tokio_postgres::Transaction<'_>,
    upload: &Upload,
) -> Result<(), SyncError> {
    if upload.may_be_code && names_only_as_code(tx, &upload.project, &upload.name).await? {
        return Err(code_not_syncable(std::slice::from_ref(&upload.name)));
    }
    Ok(())
}

/// Answers nothing when the object is stored already, else the project as it
/// stands, to judge the new bytes by.
async fn existing_object(
    app: &App,
    who: &Caller,
    upload: &Upload,
) -> Result<Option<Hold>, SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    still(&tx, who, &upload.project, |role| upload.open_to(role)).await?;
    let held = hold::require(&tx, &upload.project, Access::Write).await?;
    refuse_code(&tx, upload).await?;
    let found = tx
        .execute(
            "update objects set unreachable_since = null where project = $1 and hash = $2",
            &[&upload.project, &upload.name],
        )
        .await
        .map_err(db_err)?;
    if found == 1 {
        record_decision(&tx, who, upload).await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok((found != 1).then_some(held))
}

async fn proposal_approved(
    app: &App,
    who: &Caller,
    project: &str,
    name: &str,
) -> Result<bool, SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let row = tx
        .query_opt(
            "select 1 from decisions where project = $1 and subject_kind = 'proposal' \
             and outcome = 'approved' and subject_id = $2 limit 1",
            &[&project, &name],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(row.is_some())
}

/// Writes what an object names, each list in one statement.
async fn write_index(
    tx: &tokio_postgres::Transaction<'_>,
    who: &Caller,
    upload: &Upload,
) -> Result<(), SyncError> {
    let (project, name, inspected) = (&upload.project, &upload.name, &upload.inspected);
    let edges = &inspected.edges;
    if !edges.is_empty() {
        tx.execute(
            "insert into edges (org, project, src, dst, role, promisable) \
             select $1, $2, $3, e.dst, e.role, e.promisable \
             from unnest($4::text[], $5::text[], $6::bool[]) as e (dst, role, promisable) \
             on conflict do nothing",
            &[
                &who.org,
                project,
                name,
                &edges.iter().map(|edge| &edge.dst).collect::<Vec<_>>(),
                &edges.iter().map(|edge| &edge.role).collect::<Vec<_>>(),
                &edges.iter().map(|edge| edge.promisable).collect::<Vec<_>>(),
            ],
        )
        .await
        .map_err(db_err)?;
    }
    if let Some(decision) = &inspected.decision {
        tx.execute(
            "insert into decisions (org, project, hash, subject_kind, subject_id, outcome, declared_principal, surface) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) on conflict do nothing",
            &[
                &who.org,
                project,
                name,
                &decision.subject_kind,
                &decision.subject_id,
                &decision.outcome,
                &decision.declared_principal,
                &decision.surface,
            ],
        )
        .await
        .map_err(db_err)?;
    }
    let refs = &inspected.prompt_refs;
    if !refs.is_empty() {
        tx.execute(
            "insert into prompt_refs (org, project, proposal, ref_id, hmac, harness, session, excerpt, principal) \
             select $1, $2, $3, r.id, r.hmac, r.harness, r.session, r.excerpt, $4 \
             from unnest($5::text[], $6::text[], $7::text[], $8::text[], $9::text[]) \
             as r (id, hmac, harness, session, excerpt) on conflict do nothing",
            &[
                &who.org,
                project,
                name,
                &who.actor,
                &refs.iter().map(|r| &r.id).collect::<Vec<_>>(),
                &refs.iter().map(|r| &r.hmac).collect::<Vec<_>>(),
                &refs.iter().map(|r| &r.harness).collect::<Vec<_>>(),
                &refs.iter().map(|r| &r.session).collect::<Vec<_>>(),
                &refs.iter().map(|r| &r.excerpt).collect::<Vec<_>>(),
            ],
        )
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// The insert locks the project's usage row through the byte count, so two
/// uploads are judged one after the other and cannot both take the last room.
/// A compare-and-swap never locks that row, so uploads do not wait for one.
/// `made` turns true when the bytes are put here. Everything that takes time,
/// the queue for that row and the bucket among it, comes before the upload is in
/// the caller's name; the caller is asked for last.
async fn index_object(
    sink: &Sink,
    who: &Caller,
    upload: &Upload,
    stored: Stored,
    bytes: Vec<u8>,
    made: &mut bool,
) -> Result<bool, SyncError> {
    let mut conn = sink.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let open_to = |role| upload.open_to(role);
    ask(&tx, who, &upload.project, open_to).await?;
    let size = i32::try_from(upload.size).unwrap_or(i32::MAX);
    let kind = upload.inspected.kind.as_wire();
    let created = tx
        .execute(
            "insert into objects (org, project, hash, kind, size, uploaded_by) values ($1, $2, $3, $4, $5, $6) \
             on conflict do nothing",
            &[&who.org, &upload.project, &upload.name, &kind, &size, &who.actor],
        )
        .await
        .map_err(db_err)?
        == 1;
    if created {
        refuse_code(&tx, upload).await?;
        judge_stored(sink, &tx, upload, stored, bytes, made).await?;
        write_index(&tx, who, upload).await?;
    } else {
        hold::require(&tx, &upload.project, Access::Write).await?;
    }
    still(&tx, who, &upload.project, open_to).await?;
    record_decision(&tx, who, upload).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(created)
}

/// An upload that found the bytes there puts them again, since a refused one
/// may have just removed them. The object's new row keeps others from removing
/// them after that.
async fn judge_stored(
    sink: &Sink,
    tx: &tokio_postgres::Transaction<'_>,
    upload: &Upload,
    stored: Stored,
    bytes: Vec<u8>,
    made: &mut bool,
) -> Result<(), SyncError> {
    let held = hold::read(tx, &upload.project).await?;
    let before = Hold {
        used_bytes: held.used_bytes - i64::try_from(upload.size).unwrap_or(i64::MAX),
        ..held
    };
    held.allow(Access::Write)?;
    before.room_for(upload.size, sink.default_quota)?;
    if stored == Stored::Exists {
        let again = sink
            .store
            .put_if_absent(&upload.project, &upload.name, bytes)
            .await?;
        *made = again == Stored::Created;
    }
    Ok(())
}

async fn discard(sink: &Sink, who: &Caller, upload: &Upload) -> Result<(), SyncError> {
    let mut conn = sink.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    remove_unindexed(tx, &sink.store, &who.org, &upload.project, &upload.name).await?;
    Ok(())
}

/// Puts the bytes and indexes them. It runs on a task of its own, so a client
/// that hangs up stops neither step, and bytes it put that end with no row are
/// removed.
async fn settle(
    sink: Sink,
    who: Caller,
    upload: Upload,
    bytes: Vec<u8>,
) -> Result<bool, SyncError> {
    let stored = sink
        .store
        .put_if_absent(&upload.project, &upload.name, bytes.clone())
        .await?;
    let mut made = stored == Stored::Created;
    match index_object(&sink, &who, &upload, stored, bytes, &mut made).await {
        Ok(created) => Ok(created || stored == Stored::Created),
        Err(error) => {
            if made || error.outcome == "code-not-syncable" {
                if let Err(left) = discard(&sink, &who, &upload).await {
                    eprintln!(
                        "bytes without a row stay in the bucket until gc: {}",
                        left.outcome
                    );
                }
            }
            Err(error)
        }
    }
}

fn relayed(query: Option<&str>) -> Result<bool, SyncError> {
    match query.unwrap_or("") {
        "" | "relayed=false" => Ok(false),
        "relayed=true" => Ok(true),
        other => Err(usage(format!("bad query parameter `{other}`"))),
    }
}

async fn object_put(
    app: &App,
    who: &Caller,
    request: &ProjectRequest<'_>,
    name: &str,
    body: Body,
) -> Result<(u16, Value), SyncError> {
    let relayed = relayed(request.parts.uri.query())?;
    if !is_hash(name) {
        return Err(usage("the object name is a 64 hex hash"));
    }
    let bytes = read_body(body, MAX_OBJECT_BYTES).await?;
    take_object(app, who, request, name, bytes, relayed).await
}

/// One object, sent alone or in a batch: judged, stored, and counted when it is
/// of a never-sent class.
async fn take_object(
    app: &App,
    who: &Caller,
    request: &ProjectRequest<'_>,
    name: &str,
    bytes: Vec<u8>,
    relayed: bool,
) -> Result<(u16, Value), SyncError> {
    let ProjectRequest {
        project,
        request_id,
        ..
    } = *request;
    let sent = bytes.len();
    let done = store_object(app, who, request, name, bytes, relayed).await;
    if let Err(error) = &done {
        if NEVER_SENT.contains(&error.outcome) {
            let names = [name.to_string()];
            record_ingress(app, who, project, error, &names, sent, request_id).await?;
        }
    }
    done
}

/// A part of a batch is judged as a PUT that arrives now: the caller and the
/// hold are asked again before it, which also keeps the connection at work.
async fn take_part(
    app: &App,
    request: &ProjectRequest<'_>,
    part: Part<'_>,
) -> Result<(u16, Value), SyncError> {
    let who = admitted(app, request.parts, request.project, Access::Write).await?;
    if part.bytes.len() > MAX_OBJECT_BYTES {
        return Err(resource_limit(MAX_OBJECT_BYTES + 1));
    }
    let bytes = part.bytes.to_vec();
    take_object(app, &who, request, part.name, bytes, part.relayed).await
}

async fn object_batch(
    app: &App,
    request: &ProjectRequest<'_>,
    body: Body,
) -> Result<(u16, Value), SyncError> {
    if request.parts.uri.query().is_some() {
        return Err(usage("a batch takes no query"));
    }
    let body = match read_body(body, MAX_BATCH_BYTES).await {
        Err(refused) if refused.status == 413 => return Err(batch_too_large()),
        read => read?,
    };
    let came = Instant::now();
    let parts = parse_batch(&body)?;
    let mut results = Vec::with_capacity(parts.len());
    for part in parts {
        let taken = match came.elapsed() < BATCH_BEGINS_FOR {
            true => take_part(app, request, part).await,
            false => Err(
                unavailable("the batch had its time: send this object again")
                    .with("retryAfterSeconds", json!(0)),
            ),
        };
        let (status, body) = match taken {
            Ok(done) => done,
            Err(refused) => (refused.status, refused.body()),
        };
        results.push(json!({"name": part.name, "status": status, "body": body}));
    }
    Ok((200, json!({"v": 1, "results": results})))
}

/// The refs say too that this server takes batches, and how large.
fn with_batch_limits((status, mut body): (u16, Value)) -> (u16, Value) {
    body["batch"] = json!({"maxObjects": MAX_BATCH_OBJECTS, "maxBytes": MAX_BATCH_BYTES});
    (status, body)
}

async fn store_object(
    app: &App,
    who: &Caller,
    request: &ProjectRequest<'_>,
    name: &str,
    bytes: Vec<u8>,
    relayed: bool,
) -> Result<(u16, Value), SyncError> {
    let ProjectRequest {
        project,
        request_id,
        ..
    } = *request;
    let inspected = match inspect(name, &bytes) {
        Ok(inspected) => inspected,
        Err(refused) => {
            if !NEVER_SENT.contains(&refused.outcome) {
                refuse_secrets(name, bytes).await?;
            }
            return Err(refused);
        }
    };
    let kind = inspected.kind.as_wire();
    if who.role == Role::Reviewer && kind != "decision" {
        return Err(forbidden("a reviewer uploads decisions only"));
    }
    let bytes = refuse_secrets(name, bytes).await?;
    let upload = Upload {
        project: project.to_string(),
        name: name.to_string(),
        inspected,
        size: bytes.len(),
        request_id: request_id.to_string(),
        relayed,
        may_be_code: kind == "blob" && !reads_as_prompt(&bytes),
    };
    let Some(held) = existing_object(app, who, &upload).await? else {
        return Ok((
            200,
            json!({"v": 1, "name": name, "kind": kind, "stored": "exists"}),
        ));
    };
    if kind == "proposal" && !proposal_approved(app, who, project, name).await? {
        return Err(draft_not_syncable(&[name.to_string()]));
    }
    held.room_for(upload.size, app.project_quota_bytes)?;
    if left(request.parts) {
        return Err(unavailable(
            "the client has gone, so nothing new is stored for it",
        ));
    }
    let sink = Sink {
        db: app.db.clone(),
        store: app.store.clone(),
        default_quota: app.project_quota_bytes,
    };
    let created = tokio::spawn(settle(sink, who.clone(), upload, bytes))
        .await
        .map_err(|error| unavailable(format!("the upload task failed: {error}")))??;
    let outcome = if created { "created" } else { "exists" };
    let status = if outcome == "created" { 201 } else { 200 };
    Ok((
        status,
        json!({"v": 1, "name": name, "kind": kind, "stored": outcome}),
    ))
}

pub(crate) async fn object_get(
    app: &App,
    who: &Caller,
    project: &str,
    name: &str,
) -> Result<Vec<u8>, SyncError> {
    if !is_hash(name) {
        return Err(usage("the object name is a 64 hex hash"));
    }
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let row = tx
        .query_opt(
            "select 1 from objects where project = $1 and hash = $2",
            &[&project, &name],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    row.ok_or_else(|| object_absent(name))?;
    app.store
        .get(project, name)
        .await?
        .ok_or_else(|| object_absent(name))
}

pub(crate) async fn refs_list(
    app: &App,
    who: &Caller,
    project: &str,
) -> Result<(u16, Value), SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = conn
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(db_err)?;
    set(&tx, "app.org", &who.org).await?;
    let rows = tx
        .query(
            "select name, value, version from refs where project = $1 and value is not null order by name",
            &[&project],
        )
        .await
        .map_err(db_err)?;
    let counter = tx
        .query_opt("select version from projects where id = $1", &[&project])
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let entries: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({"ref": row.get::<_, String>(0), "value": row.get::<_, String>(1), "version": row.get::<_, i64>(2)})
        })
        .collect();
    let version: i64 = counter.map(|row| row.get(0)).unwrap_or(0);
    Ok((200, json!({"v": 1, "refs": entries, "version": version})))
}

async fn ref_get(
    app: &App,
    who: &Caller,
    project: &str,
    name: &str,
) -> Result<(u16, Value), SyncError> {
    parse_ref(name).ok_or_else(|| ref_name_invalid(name))?;
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let state = crate::cas::current_ref(&tx, project, name).await?;
    let listed = records::stored(&tx, project, name).await?;
    tx.commit().await.map_err(db_err)?;
    let mut entry = json!({"v": 1, "ref": name, "value": state.value, "version": state.version});
    if !listed.is_empty() {
        entry["records"] = json!(listed);
    }
    Ok((200, entry))
}

async fn ref_cas(
    app: &App,
    who: &Caller,
    project: &str,
    name: &str,
    body: Body,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    if !who.role.moves_refs() {
        return Err(forbidden("a reviewer does not move refs"));
    }
    let sent = read_body(body, JSON_BODY_LIMIT).await?;
    let done = move_ref(app, who, project, name, &sent, request_id).await;
    if let Err(error) = &done {
        let said = Said::Swap(name, &sent);
        note_ingress(app, who, project, request_id, said, error).await?;
    }
    done
}

async fn move_ref(
    app: &App,
    who: &Caller,
    project: &str,
    name: &str,
    sent: &[u8],
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    let request = parse_cas(sent)?;
    let mut written = format!("{name}\n{}", request.reason.as_deref().unwrap_or_default());
    for path in request.records.iter().flat_map(|records| records.keys()) {
        written.push('\n');
        written.push_str(path);
    }
    let rules = scanned(written.into_bytes()).await?;
    if !rules.is_empty() {
        return Err(secret_detected(
            "the ref name, the reason or a record path",
            &rules,
        ));
    }
    let kind = parse_ref(name).ok_or_else(|| ref_name_invalid(name))?;
    if kind == RefKind::Conflict {
        return Err(ref_server_owned(name));
    }
    if request.reset && kind != RefKind::Branch {
        return Err(reset_not_allowed());
    }
    let ctx = CasContext {
        project: project.to_string(),
        org: who.org.clone(),
        actor: who.actor.clone(),
        role: who.role,
        request_id: request_id.to_string(),
    };
    let done = cas(&app.db, &app.store, who, &ctx, name, kind, &request).await?;
    app.merges.enqueue(&who.org, project);
    Ok((
        200,
        json!({"v": 1, "ref": name, "value": done.value, "version": done.version}),
    ))
}

async fn set_policy(
    app: &App,
    who: &Caller,
    project: &str,
    body: Body,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    let sent = read_body(body, JSON_BODY_LIMIT).await?;
    let done = judge_policy(app, who, project, &sent, request_id).await;
    if let Err(error) = &done {
        if who.role == Role::Owner {
            let said = Said::Policy(&sent);
            note_ingress(app, who, project, request_id, said, error).await?;
        }
    }
    done
}

async fn judge_policy(
    app: &App,
    who: &Caller,
    project: &str,
    sent: &[u8],
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    let object = parse_body(sent)?;
    if who.role == Role::Owner {
        let rules = scanned(sent.to_vec()).await?;
        if !rules.is_empty() {
            return Err(secret_detected("the policy", &rules));
        }
    }
    tenancy::set_policy(app, who, project, object, request_id).await
}

/// The blocking rules found in a text, off the threads that serve connections.
async fn scanned(text: Vec<u8>) -> Result<Vec<String>, SyncError> {
    tokio::task::spawn_blocking(move || blocking_rules(&text))
        .await
        .map_err(|error| unavailable(format!("the secret scan failed: {error}")))
}

/// What a refused swap or policy said, to judge its class by.
enum Said<'a> {
    Swap(&'a str, &'a [u8]),
    Policy(&'a [u8]),
}

/// Whether a refused swap or policy was of a never-sent class: by the refusal
/// where only such a request gets it, else by what was sent, and then only for a
/// refusal of the content, never of the caller or of the server's state.
async fn never_sent(said: &Said<'_>, refused: &SyncError) -> bool {
    match refused.outcome {
        "draft-not-syncable" | "promised-uploaded" | "code-not-syncable" | "secret-detected"
        | "ref-name-invalid" => return true,
        _ if !matches!(refused.status, 400 | 422) => return false,
        _ => {}
    }
    let (said, allowed) = match said {
        Said::Swap(name, body) => (
            [name.as_bytes(), b"\n", body].concat(),
            parse_ref(name).is_some() && swap_members_known(body),
        ),
        Said::Policy(body) => (body.to_vec(), policy_members_known(body)),
    };
    !allowed || (refused.status == 400 && scanned(said).await.is_ok_and(|rules| !rules.is_empty()))
}

/// Writes the row of a refused swap or policy of a never-sent class. A row that
/// cannot be written leaves the refusal as it is, unless a blob waits to be
/// removed with it.
async fn note_ingress(
    app: &App,
    who: &Caller,
    project: &str,
    request_id: &str,
    said: Said<'_>,
    refused: &SyncError,
) -> Result<(), SyncError> {
    if !never_sent(&said, refused).await {
        return Ok(());
    }
    let (sent, names) = match said {
        Said::Policy(body) => (body.len(), vec!["policy".to_string()]),
        Said::Swap(_, body) => {
            let listed = refused.extra.get("names").and_then(Value::as_array);
            let names = listed
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(str::to_string));
            (body.len(), names.collect())
        }
    };
    match record_ingress(app, who, project, refused, &names, sent, request_id).await {
        Err(left) if refused.outcome == "code-not-syncable" => Err(left),
        Err(left) => {
            eprintln!(
                "a refusal of what is never sent is not counted: {}",
                left.outcome
            );
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

fn event_json(event: &EventRow) -> Value {
    let mut body = json!({
        "version": event.version,
        "ref": event.ref_name,
        "before": event.before,
        "after": event.after,
        "reset": event.reset,
        "at": event.at,
    });
    if let (Some(id), Some(object)) = (&event.request_id, body.as_object_mut()) {
        object.insert("requestId".to_string(), json!(id));
    }
    body
}

async fn read_events(
    app: &App,
    who: &Caller,
    project: &str,
    after: i64,
    limit: i64,
) -> Result<(Vec<EventRow>, bool), SyncError> {
    let mut conn = app.db.conn().await?;
    let tx = scoped(&mut conn, &who.org).await?;
    let rows = tx
        .query(
            "select version, ref, before, after, reset, \
             to_char(at at time zone 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'), request_id \
             from events where project = $1 and version > $2 order by version limit $3",
            &[&project, &after, &(limit + 1)],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let more = rows.len() as i64 > limit;
    let events = rows
        .iter()
        .take(limit as usize)
        .map(|row| EventRow {
            version: row.get(0),
            ref_name: row.get(1),
            before: row.get(2),
            after: row.get(3),
            reset: row.get(4),
            at: row.get(5),
            request_id: row.get(6),
        })
        .collect();
    Ok((events, more))
}

async fn events_feed(
    app: &App,
    who: &Caller,
    project: &str,
    query: Option<&str>,
) -> Result<(u16, Value), SyncError> {
    let parsed = parse_events_query(query)?;
    let deadline = Instant::now() + Duration::from_secs(parsed.wait);
    loop {
        let (events, more) = read_events(app, who, project, parsed.after, parsed.limit).await?;
        if !events.is_empty() || Instant::now() >= deadline {
            let last = events
                .last()
                .map(|event| event.version)
                .unwrap_or(parsed.after);
            let items: Vec<Value> = events.iter().map(event_json).collect();
            return Ok((
                200,
                json!({"v": 1, "events": items, "last": last, "more": more}),
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

enum Reply {
    Json(u16, Value),
    Bytes(&'static str, Vec<u8>),
    Empty,
    Page(web::Served),
}

fn json_reply((status, value): (u16, Value)) -> Reply {
    Reply::Json(status, value)
}

async fn string_body<const N: usize>(
    body: Body,
    fields: [&str; N],
) -> Result<[String; N], SyncError> {
    strings(&read_body(body, SHORT_BODY_LIMIT).await?, fields)
}

fn strings<const N: usize>(sent: &[u8], fields: [&str; N]) -> Result<[String; N], SyncError> {
    let object = parse_body(sent)?;
    let mut allowed: Vec<&str> = vec!["v"];
    allowed.extend(fields);
    reject_unknown(&object, &allowed)?;
    let mut out: [String; N] = std::array::from_fn(|_| String::new());
    for (slot, field) in out.iter_mut().zip(fields) {
        *slot = object
            .get(field)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| usage(format!("`{field}` is a non-empty string")))?
            .to_string();
    }
    Ok(out)
}

async fn ready(app: &App) -> Result<Reply, SyncError> {
    app.db.ping().await?;
    app.store
        .put_if_absent(HEALTH_PROJECT, "probe", b"probe".to_vec())
        .await?;
    Ok(Reply::Json(200, json!({"status": "ok"})))
}

/// Who is at the other end, if the server was told.
pub(crate) fn peer(parts: &axum::http::request::Parts) -> Option<&Peer> {
    parts
        .extensions
        .get::<ConnectInfo<Peer>>()
        .map(|ConnectInfo(peer)| peer)
}

fn client_source(app: &App, parts: &axum::http::request::Parts) -> String {
    let forwarded = app
        .settings
        .client_address_header
        .as_ref()
        .and_then(|name| parts.headers.get(name))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|value| value.trim().parse::<IpAddr>().ok());
    let direct = peer(parts).map(|peer| peer.address.ip());
    let network = match forwarded.or(direct).map(|address| address.to_canonical()) {
        Some(IpAddr::V6(address)) => format!("{:x?}", &address.segments()[..4]),
        Some(IpAddr::V4(address)) => address.to_string(),
        None => "unknown".to_string(),
    };
    crate::auth::token_hash(&network)
}

fn credential_of(parts: &axum::http::request::Parts) -> Result<String, SyncError> {
    let token = crate::auth::bearer(&parts.headers).ok_or_else(unauthenticated)?;
    Ok(crate::auth::token_hash(token))
}

/// Ends the sign-in or the project token the request came with.
async fn revoke(app: &App, parts: &axum::http::request::Parts) -> Result<(), SyncError> {
    let hash = credential_of(parts)?;
    let found = app.endings.who(hash.clone(), "", "").await?;
    let asker = found
        .filter(|asker| matches!(asker.came, Came::SignIn | Came::Token))
        .ok_or_else(unauthenticated)?;
    let (db, own) = (app.endings.db.clone(), asker.clone());
    let ending = async move {
        locks::ending(async || match &own.org {
            Some(org) => tenancy::end_grant(&db, org, &hash, &own.name).await,
            None => device::revoke(&db, &own.name, &own.chain).await,
        })
        .await
    };
    app.endings.leave(&asker, peer(parts), ending).await
}

/// Makes the next pair of tokens. A token that was used before is an ending.
async fn refresh(
    app: &App,
    parts: &axum::http::request::Parts,
    token: String,
) -> Result<Value, SyncError> {
    let hash = crate::auth::token_hash(&token);
    let found = app.endings.who(hash, "", "").await?;
    match found.filter(Asker::reuses) {
        Some(asker) => {
            let db = app.endings.db.clone();
            let ending = async move { device::reuse(&db, &token).await };
            app.endings.leave(&asker, peer(parts), ending).await?;
            Err(unauthenticated())
        }
        None => device::refresh(&app.db, &token).await,
    }
}

async fn global(
    app: &App,
    route: &Route,
    parts: &axum::http::request::Parts,
    body: Body,
) -> Result<Reply, SyncError> {
    let headers = &parts.headers;
    match route {
        Route::Health => Ok(Reply::Json(200, json!({"status": "ok"}))),
        Route::Ready => ready(app).await,
        Route::OpenApi => Ok(Reply::Json(200, crate::openapi::document())),
        Route::Device => {
            let [client] = string_body(body, ["client"]).await?;
            if client != device::CLIENT_NAME {
                return Err(usage(format!("`client` is `{}`", device::CLIENT_NAME)));
            }
            Ok(Reply::Json(
                200,
                device::start(
                    &app.db,
                    &app.settings.public_url,
                    &client_source(app, parts),
                )
                .await?,
            ))
        }
        Route::DeviceToken => {
            let [code] = string_body(body, ["deviceCode"]).await?;
            Ok(Reply::Json(200, device::poll(&app.db, &code).await?))
        }
        Route::Refresh => {
            let [token] = string_body(body, ["refreshToken"]).await?;
            Ok(Reply::Json(200, refresh(app, parts, token).await?))
        }
        Route::Revoke => {
            revoke(app, parts).await?;
            Ok(Reply::Empty)
        }
        Route::Approve => {
            let sent = read_body(body, SHORT_BODY_LIMIT).await?;
            let session = crate::auth::session(&app.db, headers).await?;
            let [code] = strings(&sent, ["userCode"])?;
            device::approve(&app.db, &session, &code).await?;
            Ok(Reply::Empty)
        }
        Route::Me => Ok(Reply::Json(200, device::whoami(&app.db, headers).await?)),
        Route::WebLink => {
            let sent = read_body(body, SHORT_BODY_LIMIT).await?;
            let session = crate::auth::session(&app.db, headers).await?;
            web_link(app, &session, parse_body(&sent)?).await
        }
        _ => Err(project_absent()),
    }
}

async fn web_link(
    app: &App,
    session: &crate::auth::Session,
    body: Map<String, Value>,
) -> Result<Reply, SyncError> {
    reject_unknown(&body, &["v", "project"])?;
    let project = match body.get("project") {
        None => None,
        Some(Value::String(project)) => Some(project.as_str()),
        Some(_) => return Err(usage("`project` is a string")),
    };
    let token = web::session::mint(&app.db, session, project).await?;
    let url = format!(
        "{}/app/sign-in?token={token}",
        app.settings.public_url.trim_end_matches('/')
    );
    Ok(Reply::Json(
        200,
        json!({"v": 1, "url": url, "expiresIn": web::session::LINK_SECONDS}),
    ))
}

struct ProjectRequest<'a> {
    parts: &'a axum::http::request::Parts,
    project: &'a str,
    uri: &'a Uri,
    request_id: &'a str,
}

async fn in_project(
    app: &App,
    route: Route,
    who: &Caller,
    request: &ProjectRequest<'_>,
    body: Body,
) -> Result<Reply, SyncError> {
    let ProjectRequest {
        project,
        uri,
        request_id,
        ..
    } = *request;
    match route {
        Route::Missing => objects_missing(app, who, project, body)
            .await
            .map(json_reply),
        Route::ObjectPut(name) => object_put(app, who, request, &name, body)
            .await
            .map(json_reply),
        Route::ObjectBatch => object_batch(app, request, body).await.map(json_reply),
        Route::ObjectGet(name) => object_get(app, who, project, &name)
            .await
            .map(|bytes| Reply::Bytes("application/octet-stream", bytes)),
        Route::Refs => refs_list(app, who, project)
            .await
            .map(with_batch_limits)
            .map(json_reply),
        Route::RefGet(name) => ref_get(app, who, project, &name).await.map(json_reply),
        Route::RefCas(name) => ref_cas(app, who, project, &name, body, request_id)
            .await
            .map(json_reply),
        Route::Events => events_feed(app, who, project, uri.query())
            .await
            .map(json_reply),
        Route::Tokens => tenancy::mint(app, who, project, body_object(body).await?, request_id)
            .await
            .map(json_reply),
        Route::Members => tenancy::members(app, who, project).await.map(json_reply),
        Route::Invitations => {
            invitation::invite(app, who, project, body_object(body).await?, request_id)
                .await
                .map(json_reply)
        }
        Route::Member(principal) => {
            let sent = parse_body(&read_body(body, SHORT_BODY_LIMIT).await?)?;
            let change =
                || tenancy::put_member(&app.db, who, project, &principal, sent.clone(), request_id);
            locks::ending(change).await.map(json_reply)
        }
        Route::MemberRemove(principal) => {
            let removal = || tenancy::remove_member(&app.db, who, project, &principal, request_id);
            locks::ending(removal).await.map(|()| Reply::Empty)
        }
        Route::Policy => tenancy::get_policy(app, who, project).await.map(json_reply),
        Route::PolicySet => set_policy(app, who, project, body, request_id)
            .await
            .map(json_reply),
        Route::Query => {
            let Query(params) = Query::<Vec<(String, String)>>::try_from_uri(uri)
                .map_err(|_| usage("the query string is malformed"))?;
            query::answer(app, who, project, &params)
                .await
                .map(|bytes| Reply::Bytes("application/json", bytes))
        }
        _ => Err(project_absent()),
    }
}

async fn body_object(body: Body) -> Result<Map<String, Value>, SyncError> {
    parse_body(&read_body(body, JSON_BODY_LIMIT).await?)
}

/// Whether the body says that it is short.
fn declared_short(headers: &HeaderMap) -> bool {
    headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length <= SHORT_BODY_LIMIT)
}

fn request_id_of(app: &App, headers: &HeaderMap) -> String {
    match headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
    {
        Some(text) if is_request_id(text) => text.to_string(),
        _ => app.mint_request_id(),
    }
}

fn split_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/p/")?;
    rest.split_once('/')
}

/// The change or removal of a member, if it is one: by somebody let in now, and a
/// change only of somebody who is a member. Nothing else comes near what is kept
/// for endings.
async fn member_ending(
    app: &App,
    route: &Route,
    parts: &axum::http::request::Parts,
    (project, access): (&str, Access),
    body: &mut Body,
    request_id: &str,
) -> Result<Option<Reply>, SyncError> {
    let (principal, changes) = match route {
        Route::Member(principal) if crate::auth::principal_ok(principal) => (principal, true),
        Route::MemberRemove(principal) => (principal, false),
        _ => return Ok(None),
    };
    let hash = credential_of(parts)?;
    let about = if changes { principal } else { "" };
    let asker = app
        .endings
        .who(hash, project, about)
        .await?
        .ok_or_else(unauthenticated)?;
    let who = asker.caller(access)?;
    peer(parts).into_iter().for_each(Peer::gives_back_its_turn);
    if changes && !asker.about_a_member {
        return Ok(None);
    }
    let sent = if changes {
        let body = std::mem::take(body);
        Some(parse_body(&read_body(body, SHORT_BODY_LIMIT).await?)?)
    } else {
        None
    };
    tenancy::owner(&who)?;
    let db = app.endings.db.clone();
    let (project, principal) = (project.to_string(), principal.clone());
    let request_id = request_id.to_string();
    let ending = async move {
        match sent {
            Some(sent) => {
                let change = || {
                    tenancy::put_member(&db, &who, &project, &principal, sent.clone(), &request_id)
                };
                locks::ending(change).await.map(json_reply)
            }
            None => {
                let removal =
                    || tenancy::remove_member(&db, &who, &project, &principal, &request_id);
                locks::ending(removal).await.map(|()| Reply::Empty)
            }
        }
    };
    app.endings
        .carry_out(&asker, peer(parts), ending)
        .await
        .map(Some)
}

struct Trace {
    route: &'static str,
    project: Option<String>,
}

async fn answer(
    app: &App,
    parts: &axum::http::request::Parts,
    body: Body,
    request_id: &str,
    trace: &mut Trace,
) -> Result<Reply, SyncError> {
    let path = parts.uri.path();
    if web::owns(path) {
        let served = web::handle(app, parts, body, request_id).await;
        trace.route = served.route;
        trace.project = served.project.clone();
        return Ok(Reply::Page(served));
    }
    if let Some(route) = parse_global_route(&parts.method, path) {
        trace.route = route.template();
        return global(app, &route, parts, body).await;
    }
    let (project, rest) = split_path(path).ok_or_else(project_absent)?;
    if !project_name_ok(project) {
        return Err(project_absent());
    }
    trace.project = Some(project.to_string());
    let found = matched(&parts.method, rest);
    let access = found.map_or(Access::Read, |(route, _)| route.access);
    let route = found.map(|(route, name)| (route.build)(name));
    if let Some(route) = &route {
        trace.route = route.template();
    }
    if app.settings.mode == AuthMode::Token && crate::auth::bearer(&parts.headers).is_none() {
        return Err(unauthenticated());
    }
    let mut body = body;
    if let Some(route) = route
        .as_ref()
        .filter(|_| app.settings.mode == AuthMode::Token)
    {
        let about = (project, access);
        if let Some(reply) = member_ending(app, route, parts, about, &mut body, request_id).await? {
            return Ok(reply);
        }
    }
    if matches!(route, Some(Route::Missing)) {
        if !declared_short(&parts.headers) {
            admitted(app, parts, project, access).await?;
        }
        body = Body::from(read_body(body, JSON_BODY_LIMIT).await?);
    }
    let who = admitted(app, parts, project, access).await?;
    let waits = matches!(route, Some(Route::Events | Route::Query));
    if let Some(peer) = peer(parts).filter(|_| waits) {
        let longest = Duration::from_secs(WAIT_MAX_SECONDS).max(app.settings.query.timeout);
        peer.waits(&who.counted_for(), longest);
    }
    let route = route.ok_or_else(|| usage(format!("no route for {} {rest}", parts.method)))?;
    let request = ProjectRequest {
        parts,
        project,
        uri: &parts.uri,
        request_id,
    };
    let reply = in_project(app, route, &who, &request, body).await?;
    if waits {
        admitted(app, parts, project, access).await?;
    }
    Ok(reply)
}

/// Set once the client of an upload has gone. What is left of the upload is
/// still judged and counted, and nothing new of it is stored.
#[derive(Clone, Default)]
struct Gone(Arc<AtomicBool>);

fn left(parts: &axum::http::request::Parts) -> bool {
    parts
        .extensions
        .get::<Gone>()
        .is_some_and(|gone| gone.0.load(Ordering::SeqCst))
}

/// A task that a client may leave. Dropped before it is done, it goes on while
/// there is a turn for it, and is ended where it stands when there is none.
struct Outliving<T: Send + 'static> {
    task: Option<JoinHandle<T>>,
    turns: Arc<Semaphore>,
    gone: Gone,
}

impl<T: Send + 'static> Drop for Outliving<T> {
    fn drop(&mut self) {
        let Some(task) = self.task.take().filter(|task| !task.is_finished()) else {
            return;
        };
        self.gone.0.store(true, Ordering::SeqCst);
        match self.turns.clone().try_acquire_owned() {
            Ok(turn) => {
                tokio::spawn(async move {
                    let _ = task.await;
                    drop(turn);
                });
            }
            Err(_) => task.abort(),
        }
    }
}

async fn outliving<T: Send + 'static>(
    turns: &Arc<Semaphore>,
    gone: Gone,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, JoinError> {
    let mut held = Outliving {
        task: Some(tokio::spawn(work)),
        turns: turns.clone(),
        gone,
    };
    held.task
        .as_mut()
        .expect("the task is taken only by the drop")
        .await
}

fn is_upload(parts: &axum::http::request::Parts) -> bool {
    split_path(parts.uri.path())
        .and_then(|(_, rest)| matched(&parts.method, rest))
        .map(|(route, name)| (route.build)(name))
        .is_some_and(|route| matches!(route, Route::ObjectPut(_) | Route::ObjectBatch))
}

/// Answers an upload on a task of its own, from before the caller is asked for:
/// the server may hold the whole body by then, and a client that hangs up after
/// its last byte stops neither the judging nor the row of a refusal.
async fn answer_upload(
    app: &Arc<App>,
    parts: &axum::http::request::Parts,
    body: Body,
    request_id: &str,
    trace: &mut Trace,
) -> Result<Reply, SyncError> {
    let turns = app.outliving.clone();
    let (app, mut parts, request_id) = (app.clone(), parts.clone(), request_id.to_string());
    let gone = Gone::default();
    parts.extensions.insert(gone.clone());
    let answered = outliving(&turns, gone, async move {
        let mut seen = Trace {
            route: "unmatched",
            project: None,
        };
        let outcome = answer(&app, &parts, body, &request_id, &mut seen).await;
        (outcome, seen)
    });
    let (outcome, seen) = answered
        .await
        .map_err(|error| unavailable(format!("the upload task failed: {error}")))?;
    *trace = seen;
    outcome
}

/// The caller, if there is one now and the project is not held. A request that
/// waited asks again before it answers: the sign-in may have ended meanwhile.
async fn admitted(
    app: &App,
    parts: &axum::http::request::Parts,
    project: &str,
    access: Access,
) -> Result<Caller, SyncError> {
    let who = caller(
        &app.db,
        app.settings.mode,
        &app.open_projects,
        &parts.headers,
        project,
    )
    .await?;
    hold::gate(&app.db, &who.org, project, access).await?;
    if let Some(peer) = peer(parts) {
        peer.works(&who.counted_for());
    }
    Ok(who)
}

fn log_line(
    method: &Method,
    trace: &Trace,
    status: u16,
    outcome: &str,
    request_id: &str,
    started: Instant,
) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let line = json!({
        "at": at,
        "level": "info",
        "requestId": request_id,
        "method": method.as_str(),
        "route": trace.route,
        "project": trace.project,
        "status": status,
        "outcome": outcome,
        "ms": started.elapsed().as_millis() as u64,
    });
    let _ = log().send(format!("{line}\n"));
}

/// How many lines of the log may wait to be written.
const LOG_LINES: usize = 8192;

/// A thread of its own writes the log, as many lines at once as have come, so
/// that no request waits while the line of another one is written. Only when
/// so many wait that no more fit does a request wait, as it would for stdout.
fn log() -> &'static SyncSender<String> {
    static LOG: OnceLock<SyncSender<String>> = OnceLock::new();
    LOG.get_or_init(|| {
        let (sent, came) = sync_channel::<String>(LOG_LINES);
        std::thread::spawn(move || {
            while let Ok(mut lines) = came.recv() {
                lines.extend(came.try_iter().take(LOG_LINES));
                let _ = std::io::stdout().lock().write_all(lines.as_bytes());
            }
        });
        sent
    })
}

async fn handle(State(app): State<Arc<App>>, request: Request) -> Response<Body> {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let request_id = request_id_of(&app, &parts.headers);
    let mut trace = Trace {
        route: "unmatched",
        project: None,
    };
    peer(&parts).into_iter().for_each(Peer::step);
    if let Some(peer) = peer(&parts).filter(|peer| peer.crowds()) {
        let turn = app.crowding.clone().acquire_owned().await.ok();
        peer.has_its_turn(turn);
    }
    let outcome = if is_upload(&parts) {
        answer_upload(&app, &parts, body, &request_id, &mut trace).await
    } else {
        answer(&app, &parts, body, &request_id, &mut trace).await
    };
    let (mut response, label) = match outcome {
        Ok(Reply::Json(status, value)) => (json_response(status, &value, &request_id), "ok"),
        Ok(Reply::Bytes(content, bytes)) => (bytes_response(content, bytes, &request_id), "ok"),
        Ok(Reply::Empty) => (empty_response(&request_id), "ok"),
        Ok(Reply::Page(served)) => {
            let outcome = served.outcome;
            (served.into_response(&request_id), outcome)
        }
        Err(error) => (error_response(&error, &request_id), error.outcome),
    };
    if let Some(peer) = peer(&parts) {
        let status = response.status();
        peer.answered(status.is_client_error() || status.is_server_error());
    }
    crate::client_age::announce(&parts.headers, SystemTime::now(), response.headers_mut());
    log_line(
        &parts.method,
        &trace,
        response.status().as_u16(),
        label,
        &request_id,
        started,
    );
    response
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3::S3Config;
    use crate::transport::Transport;

    fn hash(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    #[test]
    fn routes_split_on_the_colon_suffixes_and_methods() {
        assert!(matches!(
            parse_route(&Method::POST, "objects:missing"),
            Some(Route::Missing)
        ));
        assert!(parse_route(&Method::GET, "objects:missing").is_none());
        assert!(
            matches!(parse_route(&Method::POST, "refs/branches/main:cas"), Some(Route::RefCas(name)) if name == "branches/main")
        );
        assert!(
            matches!(parse_route(&Method::GET, "refs/branches/main"), Some(Route::RefGet(name)) if name == "branches/main")
        );
        assert!(parse_route(&Method::DELETE, "refs").is_none());
    }

    #[test]
    fn a_cas_body_is_parsed_strictly() {
        let good =
            json!({"expected": null, "next": hash('a'), "closure": [hash('a')], "reason": "sync"})
                .to_string();
        let parsed = parse_cas(good.as_bytes()).expect("valid");
        assert_eq!(
            (parsed.expected, parsed.next.as_deref()),
            (None, Some(hash('a').as_str()))
        );
        let unknown =
            json!({"expected": null, "next": null, "closure": [], "merge": true}).to_string();
        assert_eq!(
            parse_cas(unknown.as_bytes()).expect_err("unknown").outcome,
            "usage"
        );
        let short = json!({"expected": "1111", "next": null, "closure": []}).to_string();
        assert_eq!(
            parse_cas(short.as_bytes()).expect_err("short hash").outcome,
            "usage"
        );
        let version = json!({"v": 2, "expected": null, "next": null, "closure": []}).to_string();
        assert_eq!(
            parse_cas(version.as_bytes()).expect_err("v").outcome,
            "unsupported-version"
        );
        let missing = json!({"expected": null, "next": null}).to_string();
        assert_eq!(
            parse_cas(missing.as_bytes()).expect_err("closure").outcome,
            "usage"
        );
    }

    #[test]
    fn the_events_query_is_bounded() {
        let parsed = parse_events_query(Some("after=7&wait=0&limit=10")).expect("valid");
        assert_eq!((parsed.after, parsed.wait, parsed.limit), (7, 0, 10));
        for bad in [
            "wait=31",
            "limit=0",
            "limit=1001",
            "after=-1",
            "after=x",
            "foo=1",
        ] {
            assert_eq!(
                parse_events_query(Some(bad)).err().map(|e| e.outcome),
                Some("usage"),
                "{bad}"
            );
        }
        let defaults = parse_events_query(None).expect("defaults");
        assert_eq!(
            (defaults.after, defaults.wait, defaults.limit),
            (0, 25, 1000)
        );
    }

    fn offline_app() -> App {
        let transport = Transport::new(false, None).expect("transport");
        let db = Db::connect("postgres://nobody@127.0.0.1:1/none", None, &transport)
            .expect("a parsable url");
        let config = S3Config {
            endpoint: "http://127.0.0.1:1".to_string(),
            bucket: "none".to_string(),
            access_key: "none".to_string(),
            secret_key: "none".to_string(),
        };
        let store = ObjectStore::new(&config, &transport).expect("a store that never connects");
        App::new(
            db,
            store,
            Settings {
                mode: AuthMode::Open,
                public_url: "http://127.0.0.1".to_string(),
                client_address_header: None,
                query: QueryConfig::new(std::path::PathBuf::from("unused")),
            },
        )
    }

    async fn cas_outcome(name: &str, body: &str) -> &'static str {
        let who = Caller {
            credential: crate::auth::Credential::Anonymous,
            org: "open".to_string(),
            actor: "anonymous".to_string(),
            role: Role::Owner,
            limit: None,
        };
        match ref_cas(
            &offline_app(),
            &who,
            "p",
            name,
            Body::from(body.to_string()),
            "rid",
        )
        .await
        {
            Ok(_) => "ok",
            Err(error) => error.outcome,
        }
    }

    #[tokio::test]
    async fn a_bad_body_is_answered_before_a_bad_ref_name_as_i09_orders_the_checks() {
        let valid = json!({"expected": null, "next": hash('a'), "closure": []}).to_string();
        let unknown =
            json!({"expected": null, "next": null, "closure": [], "merge": true}).to_string();
        let version = json!({"v": 2, "expected": null, "next": null, "closure": []}).to_string();
        assert_eq!(cas_outcome("heads/main", "{not json").await, "usage");
        assert_eq!(cas_outcome("heads/main", &unknown).await, "usage");
        assert_eq!(
            cas_outcome("heads/main", &version).await,
            "unsupported-version"
        );
        assert_eq!(cas_outcome("conflicts/c1", &unknown).await, "usage");
        assert_eq!(cas_outcome("heads/main", &valid).await, "ref-name-invalid");
        assert_eq!(
            cas_outcome("conflicts/c1", &valid).await,
            "ref-server-owned"
        );
    }

    /// A new route fails here until someone says what it does while the operator
    /// holds its project; `tests/routes.rs` then asks a held server.
    #[test]
    fn every_route_has_a_decision_for_a_held_project() {
        use Access::{Open, Read, Write};
        let decided = [
            ("GET", "/healthz", Open),
            ("GET", "/readyz", Open),
            ("GET", "/openapi.json", Open),
            ("POST", "/v1/auth/device", Open),
            ("POST", "/v1/auth/token", Open),
            ("POST", "/v1/auth/refresh", Open),
            ("POST", "/v1/auth/revoke", Open),
            ("POST", "/v1/auth/device/approve", Open),
            ("GET", "/v1/auth/me", Open),
            ("POST", "/v1/auth/web-links", Open),
            ("POST", "/v1/p/{project}/objects:missing", Read),
            ("POST", "/v1/p/{project}/objects", Write),
            ("PUT", "/v1/p/{project}/objects/{sha256}", Write),
            ("GET", "/v1/p/{project}/objects/{sha256}", Read),
            ("GET", "/v1/p/{project}/refs", Read),
            ("POST", "/v1/p/{project}/refs/{ref}:cas", Write),
            ("GET", "/v1/p/{project}/refs/{ref}", Read),
            ("GET", "/v1/p/{project}/events", Read),
            ("POST", "/v1/p/{project}/tokens", Write),
            ("GET", "/v1/p/{project}/members", Read),
            ("PUT", "/v1/p/{project}/members/{principal}", Write),
            ("DELETE", "/v1/p/{project}/members/{principal}", Read),
            ("POST", "/v1/p/{project}/invitations", Write),
            ("GET", "/v1/p/{project}/policy", Read),
            ("PUT", "/v1/p/{project}/policy", Write),
            ("GET", "/v1/p/{project}/q", Read),
            ("GET", "/app", Open),
            ("GET", "/app/style.css", Open),
            ("GET", "/app/sign-in", Open),
            ("POST", "/app/sign-in", Open),
            ("POST", "/app/sign-out", Open),
            ("GET", "/app/approve", Read),
            ("POST", "/app/approve", Open),
            ("POST", "/app/join", Write),
            ("GET", "/app/p/{project}", Read),
            ("GET", "/app/p/{project}/spec", Read),
            ("GET", "/app/p/{project}/diff", Read),
            ("GET", "/app/p/{project}/drift", Read),
            ("GET", "/app/p/{project}/decisions", Read),
            ("GET", "/app/p/{project}/proposals", Read),
            ("GET", "/app/p/{project}/conflicts", Read),
        ];
        assert_eq!(route_table(), decided);
    }

    #[test]
    fn member_routes_decode_the_principal_and_logs_use_templates() {
        let route = parse_route(&Method::PUT, "members/lead%40example.org").expect("member");
        assert_eq!(route, Route::Member("lead@example.org".to_string()));
        assert_eq!(route.template(), "/v1/p/{project}/members/{principal}");
        assert!(parse_route(&Method::GET, "q").is_some());
    }

    fn contract_fixtures(interface: &str) -> Vec<(String, bool, Value)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/contracts")
            .join(interface);
        let found: Vec<(String, bool, Value)> = std::fs::read_dir(dir)
            .expect("the fixtures are readable")
            .map(|entry| {
                let path = entry.expect("an entry").path();
                let name = path
                    .file_name()
                    .expect("a name")
                    .to_string_lossy()
                    .into_owned();
                let valid = name.starts_with("valid-");
                assert!(valid || name.starts_with("invalid-"), "{name}");
                let text = std::fs::read_to_string(path).expect("readable");
                (name, valid, serde_json::from_str(&text).expect("JSON"))
            })
            .collect();
        for wanted in [true, false] {
            assert!(
                found
                    .iter()
                    .filter(|(_, valid, _)| *valid == wanted)
                    .count()
                    >= 5
            );
        }
        found
    }

    #[test]
    fn i09_request_fixtures_parse_or_are_refused_with_their_outcome() {
        for (name, valid, fixture) in contract_fixtures("I-09") {
            let body = fixture["body"].to_string();
            let parsed = match fixture["route"].as_str() {
                Some("cas") => parse_cas(body.as_bytes()).map(|_| ()),
                Some("missing") => parse_missing(body.as_bytes()).map(|_| ()),
                Some("events") => parse_events_query(fixture["query"].as_str()).map(|_| ()),
                Some("ref") => {
                    let asked = fixture["name"].as_str().expect("a ref name");
                    crate::refname::parse_ref(asked)
                        .map(|_| ())
                        .ok_or_else(|| crate::wire::ref_name_invalid(asked))
                }
                other => panic!("{name}: no route {other:?}"),
            };
            match parsed {
                Ok(()) => assert!(valid, "{name} was accepted"),
                Err(error) => {
                    assert!(!valid, "{name} was refused: {}", error.detail);
                    assert_eq!(Some(error.outcome), fixture["outcome"].as_str(), "{name}");
                }
            }
        }
    }

    #[tokio::test]
    async fn offline_app_starts_its_merge_worker() {
        offline_app().merges.enqueue("open", "p");
    }

    /// More callers than there are turns, all of which hang up: as many tasks as
    /// there are turns go on, and the others end.
    #[tokio::test]
    async fn work_that_outlives_its_request_is_bounded() {
        let turns = Arc::new(Semaphore::new(OUTLIVING));
        let alive = Arc::new(());
        let callers: Vec<_> = (0..OUTLIVING + 8)
            .map(|_| {
                let (turns, alive) = (turns.clone(), alive.clone());
                tokio::spawn(async move {
                    outliving(&turns, Gone::default(), async move {
                        let _alive = alive;
                        std::future::pending::<()>().await
                    })
                    .await
                })
            })
            .collect();
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&alive), 1 + OUTLIVING + 8);
        callers.iter().for_each(|caller| caller.abort());
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&alive), 1 + OUTLIVING);
        assert_eq!(turns.available_permits(), 0);
    }

    #[test]
    fn a_missing_body_needs_one_to_ten_thousand_hashes() {
        assert!(parse_missing(json!({"names": []}).to_string().as_bytes()).is_err());
        assert!(
            parse_missing(json!({"v": 1, "names": [hash('a')]}).to_string().as_bytes()).is_ok()
        );
        assert!(
            parse_missing(json!({"names": [hash('a')], "x": 1}).to_string().as_bytes()).is_err()
        );
    }

    #[tokio::test]
    async fn the_served_openapi_document_matches_its_golden_and_names_every_route() {
        let request = Request::builder()
            .uri("/openapi.json")
            .body(Body::empty())
            .expect("a request");
        let served = handle(State(Arc::new(offline_app())), request).await;
        assert_eq!(served.status(), 200);
        let bytes = to_bytes(served.into_body(), JSON_BODY_LIMIT)
            .await
            .expect("a body");
        let served: Value = serde_json::from_slice(&bytes).expect("JSON");
        let golden: Value =
            serde_json::from_str(include_str!("../tests/snapshots/openapi.json")).expect("golden");
        assert_eq!(served, golden, "{served:#}");

        let hash = hash('a');
        let project = [
            ("POST", "objects:missing".to_string()),
            ("POST", "objects".to_string()),
            ("PUT", format!("objects/{hash}")),
            ("GET", format!("objects/{hash}")),
            ("GET", "refs".to_string()),
            ("GET", "refs/branches/main".to_string()),
            ("POST", "refs/branches/main:cas".to_string()),
            ("GET", "events".to_string()),
            ("POST", "tokens".to_string()),
            ("GET", "members".to_string()),
            ("PUT", "members/a".to_string()),
            ("DELETE", "members/a".to_string()),
            ("POST", "invitations".to_string()),
            ("GET", "policy".to_string()),
            ("PUT", "policy".to_string()),
            ("GET", "q".to_string()),
        ];
        let global = [
            ("GET", "/healthz"),
            ("GET", "/readyz"),
            ("GET", "/openapi.json"),
            ("POST", "/v1/auth/device"),
            ("POST", "/v1/auth/token"),
            ("POST", "/v1/auth/refresh"),
            ("POST", "/v1/auth/revoke"),
            ("POST", "/v1/auth/device/approve"),
            ("GET", "/v1/auth/me"),
            ("POST", "/v1/auth/web-links"),
        ];
        let method = |name: &str| Method::from_bytes(name.as_bytes()).expect("a method");
        let routed = project
            .iter()
            .map(|(name, rest)| (*name, parse_route(&method(name), rest)))
            .chain(
                global
                    .iter()
                    .map(|(name, path)| (*name, parse_global_route(&method(name), path))),
            );
        let mut described = 0;
        for (name, route) in routed {
            let template = route.expect("a route").template();
            assert!(
                served["paths"][template][name.to_lowercase()].is_object(),
                "{name} {template} is not described"
            );
            described += 1;
        }
        let operations: usize = served["paths"]
            .as_object()
            .expect("paths")
            .values()
            .filter_map(Value::as_object)
            .map(|item| item.keys().filter(|key| *key != "parameters").count())
            .sum();
        assert_eq!(operations, described);
    }
}
