#![cfg(feature = "proto")]

use crate::auth::{project_name_ok, Auth, Principal};
use crate::cas::{cas, CasContext, CasRequest};
use crate::db::Db;
use crate::envelope::inspect;
use crate::refname::{parse_ref, RefKind};
use crate::s3::{ObjectStore, Stored};
use crate::wire::{
    draft_not_syncable, is_hash, is_request_id, object_absent, project_absent, ref_name_invalid, ref_server_owned,
    reset_not_allowed, resource_limit, unsupported_version, usage, SyncError, EVENT_LIMIT_MAX, MAX_NAMES,
    MAX_OBJECT_BYTES, REASON_MAX, WAIT_DEFAULT_SECONDS, WAIT_MAX_SECONDS,
};
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use axum::Router;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const JSON_BODY_LIMIT: usize = 4 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CAS_MEMBERS: [&str; 8] = ["v", "expected", "next", "closure", "promised", "decisions", "reason", "reset"];

pub struct App {
    pub db: Db,
    pub store: ObjectStore,
    pub auth: Auth,
    minted: AtomicU64,
}

impl App {
    pub fn new(db: Db, store: ObjectStore, auth: Auth) -> App {
        App {
            db,
            store,
            auth,
            minted: AtomicU64::new(0),
        }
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

enum Route {
    Missing,
    ObjectPut(String),
    ObjectGet(String),
    Refs,
    RefGet(String),
    RefCas(String),
    Events,
}

fn parse_route(method: &Method, rest: &str) -> Option<Route> {
    if rest == "objects:missing" {
        return (method == Method::POST).then_some(Route::Missing);
    }
    if let Some(name) = rest.strip_prefix("objects/") {
        return match *method {
            Method::PUT => Some(Route::ObjectPut(name.to_string())),
            Method::GET => Some(Route::ObjectGet(name.to_string())),
            _ => None,
        };
    }
    if rest == "refs" {
        return (method == Method::GET).then_some(Route::Refs);
    }
    if let Some(name) = rest.strip_prefix("refs/") {
        if let Some(base) = name.strip_suffix(":cas") {
            return (method == Method::POST).then(|| Route::RefCas(base.to_string()));
        }
        return (method == Method::GET).then(|| Route::RefGet(name.to_string()));
    }
    (rest == "events" && method == Method::GET).then_some(Route::Events)
}

fn json_response(status: u16, body: &Value, request_id: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert("x-request-id", value);
    }
    response
}

fn bytes_response(bytes: Vec<u8>, request_id: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("application/octet-stream"));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert("x-request-id", value);
    }
    response
}

fn error_response(error: &SyncError, request_id: &str) -> Response<Body> {
    let mut response = json_response(error.status, &error.body(), request_id);
    if let Some(seconds) = error.extra.get("retryAfterSeconds").and_then(Value::as_u64) {
        response.headers_mut().insert("retry-after", HeaderValue::from(seconds));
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

fn hash_list(object: &Map<String, Value>, field: &str, required: bool) -> Result<Vec<String>, SyncError> {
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
    for pair in query.unwrap_or("").split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let number: i64 = value
            .parse()
            .map_err(|_| usage(format!("query parameter `{key}` is not an integer")))?;
        match key {
            "after" if number >= 0 => parsed.after = number,
            "wait" if (0..=WAIT_MAX_SECONDS as i64).contains(&number) => parsed.wait = number as u64,
            "limit" if (1..=EVENT_LIMIT_MAX).contains(&number) => parsed.limit = number,
            _ => return Err(usage(format!("bad query parameter `{key}={value}`"))),
        }
    }
    Ok(parsed)
}

async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, SyncError> {
    match to_bytes(body, limit).await {
        Ok(bytes) => Ok(bytes.to_vec()),
        Err(_) => Err(resource_limit(limit + 1)),
    }
}

async fn objects_missing(app: &App, project: &str, body: Body) -> Result<(u16, Value), SyncError> {
    let names = parse_missing(&read_body(body, JSON_BODY_LIMIT).await?)?;
    let missing = app.db.missing(project, &names).await?;
    Ok((200, json!({"v": 1, "missing": missing})))
}

async fn object_put(
    app: &App,
    who: &Principal,
    project: &str,
    name: &str,
    body: Body,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    if !is_hash(name) {
        return Err(usage("the object name is a 64 hex hash"));
    }
    let bytes = read_body(body, MAX_OBJECT_BYTES).await?;
    let inspected = inspect(name, &bytes)?;
    let kind = inspected.kind.as_wire();
    if app.db.has_object(project, name).await? {
        return Ok((200, json!({"v": 1, "name": name, "kind": kind, "stored": "exists"})));
    }
    if kind == "proposal" && !app.db.is_approved_proposal(project, name).await? {
        let names = [name.to_string()];
        app.db
            .record_ingress(project, &who.org, "draft-not-syncable", &names, request_id)
            .await?;
        return Err(draft_not_syncable(&names));
    }
    let size = bytes.len();
    let stored = app.store.put_if_absent(project, name, bytes).await?;
    let created = app.db.index_object(project, name, &inspected, size).await?;
    let outcome = if created || stored == Stored::Created { "created" } else { "exists" };
    let status = if outcome == "created" { 201 } else { 200 };
    Ok((status, json!({"v": 1, "name": name, "kind": kind, "stored": outcome})))
}

async fn object_get(app: &App, project: &str, name: &str) -> Result<Vec<u8>, SyncError> {
    if !is_hash(name) {
        return Err(usage("the object name is a 64 hex hash"));
    }
    if !app.db.has_object(project, name).await? {
        return Err(object_absent(name));
    }
    app.store.get(project, name).await?.ok_or_else(|| object_absent(name))
}

async fn refs_list(app: &App, project: &str) -> Result<(u16, Value), SyncError> {
    let (refs, version) = app.db.list_refs(project).await?;
    let entries: Vec<Value> = refs
        .iter()
        .map(|(name, value, version)| json!({"ref": name, "value": value, "version": version}))
        .collect();
    Ok((200, json!({"v": 1, "refs": entries, "version": version})))
}

async fn ref_get(app: &App, project: &str, name: &str) -> Result<(u16, Value), SyncError> {
    parse_ref(name).ok_or_else(|| ref_name_invalid(name))?;
    let state = app.db.get_ref(project, name).await?;
    Ok((200, json!({"v": 1, "ref": name, "value": state.value, "version": state.version})))
}

async fn ref_cas(
    app: &App,
    who: &Principal,
    project: &str,
    name: &str,
    body: Body,
    request_id: &str,
) -> Result<(u16, Value), SyncError> {
    let request = parse_cas(&read_body(body, JSON_BODY_LIMIT).await?)?;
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
        request_id: request_id.to_string(),
    };
    match cas(&app.db, &ctx, name, kind, &request).await {
        Ok(done) => Ok((200, json!({"v": 1, "ref": name, "value": done.value, "version": done.version}))),
        Err(error) => {
            note_ingress(app, &ctx, &error).await;
            Err(error)
        }
    }
}

async fn note_ingress(app: &App, ctx: &CasContext, error: &SyncError) {
    if error.outcome != "draft-not-syncable" && error.outcome != "promised-uploaded" {
        return;
    }
    let names: Vec<String> = error
        .extra
        .get("names")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let _ = app
        .db
        .record_ingress(&ctx.project, &ctx.org, error.outcome, &names, &ctx.request_id)
        .await;
}

fn event_json(event: &crate::db::EventRow) -> Value {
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

async fn events_feed(app: &App, project: &str, query: Option<&str>) -> Result<(u16, Value), SyncError> {
    let parsed = parse_events_query(query)?;
    let deadline = Instant::now() + Duration::from_secs(parsed.wait);
    loop {
        let (events, more) = app.db.events(project, parsed.after, parsed.limit).await?;
        if !events.is_empty() || Instant::now() >= deadline {
            let last = events.last().map(|event| event.version).unwrap_or(parsed.after);
            let items: Vec<Value> = events.iter().map(event_json).collect();
            return Ok((200, json!({"v": 1, "events": items, "last": last, "more": more})));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

enum Reply {
    Json(u16, Value),
    Bytes(Vec<u8>),
}

async fn dispatch(
    app: &App,
    route: Route,
    who: &Principal,
    project: &str,
    query: Option<&str>,
    body: Body,
    request_id: &str,
) -> Result<Reply, SyncError> {
    let json_reply = |(status, value): (u16, Value)| Reply::Json(status, value);
    match route {
        Route::Missing => objects_missing(app, project, body).await.map(json_reply),
        Route::ObjectPut(name) => object_put(app, who, project, &name, body, request_id)
            .await
            .map(json_reply),
        Route::ObjectGet(name) => object_get(app, project, &name).await.map(Reply::Bytes),
        Route::Refs => refs_list(app, project).await.map(json_reply),
        Route::RefGet(name) => ref_get(app, project, &name).await.map(json_reply),
        Route::RefCas(name) => ref_cas(app, who, project, &name, body, request_id).await.map(json_reply),
        Route::Events => events_feed(app, project, query).await.map(json_reply),
    }
}

fn request_id_of(app: &App, headers: &HeaderMap) -> String {
    match headers.get("x-request-id").and_then(|value| value.to_str().ok()) {
        Some(text) if is_request_id(text) => text.to_string(),
        _ => app.mint_request_id(),
    }
}

fn split_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/p/")?;
    rest.split_once('/')
}

async fn handle(State(app): State<Arc<App>>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let request_id = request_id_of(&app, &parts.headers);
    let outcome = answer(&app, &parts, body, &request_id).await;
    match outcome {
        Ok(Reply::Json(status, value)) => json_response(status, &value, &request_id),
        Ok(Reply::Bytes(bytes)) => bytes_response(bytes, &request_id),
        Err(error) => error_response(&error, &request_id),
    }
}

async fn answer(
    app: &App,
    parts: &axum::http::request::Parts,
    body: Body,
    request_id: &str,
) -> Result<Reply, SyncError> {
    let (project, rest) = split_path(parts.uri.path()).ok_or_else(project_absent)?;
    if !project_name_ok(project) {
        return Err(project_absent());
    }
    let who = app.auth.principal(&app.db, &parts.headers, project).await?;
    let route = parse_route(&parts.method, rest).ok_or_else(|| usage(format!("no route for {} {rest}", parts.method)))?;
    dispatch(app, route, &who, project, parts.uri.query(), body, request_id).await
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthMode;
    use crate::s3::S3Config;

    fn hash(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    #[test]
    fn routes_split_on_the_colon_suffixes_and_methods() {
        assert!(matches!(parse_route(&Method::POST, "objects:missing"), Some(Route::Missing)));
        assert!(parse_route(&Method::GET, "objects:missing").is_none());
        assert!(matches!(parse_route(&Method::POST, "refs/branches/main:cas"), Some(Route::RefCas(name)) if name == "branches/main"));
        assert!(matches!(parse_route(&Method::GET, "refs/branches/main"), Some(Route::RefGet(name)) if name == "branches/main"));
        assert!(parse_route(&Method::DELETE, "refs").is_none());
    }

    #[test]
    fn a_cas_body_is_parsed_strictly() {
        let good = json!({"expected": null, "next": hash('a'), "closure": [hash('a')], "reason": "sync"}).to_string();
        let parsed = parse_cas(good.as_bytes()).expect("valid");
        assert_eq!((parsed.expected, parsed.next.as_deref()), (None, Some(hash('a').as_str())));
        let unknown = json!({"expected": null, "next": null, "closure": [], "merge": true}).to_string();
        assert_eq!(parse_cas(unknown.as_bytes()).expect_err("unknown").outcome, "usage");
        let short = json!({"expected": "1111", "next": null, "closure": []}).to_string();
        assert_eq!(parse_cas(short.as_bytes()).expect_err("short hash").outcome, "usage");
        let version = json!({"v": 2, "expected": null, "next": null, "closure": []}).to_string();
        assert_eq!(parse_cas(version.as_bytes()).expect_err("v").outcome, "unsupported-version");
        let missing = json!({"expected": null, "next": null}).to_string();
        assert_eq!(parse_cas(missing.as_bytes()).expect_err("closure").outcome, "usage");
    }

    #[test]
    fn the_events_query_is_bounded() {
        let parsed = parse_events_query(Some("after=7&wait=0&limit=10")).expect("valid");
        assert_eq!((parsed.after, parsed.wait, parsed.limit), (7, 0, 10));
        for bad in ["wait=31", "limit=0", "limit=1001", "after=-1", "after=x", "foo=1"] {
            assert_eq!(parse_events_query(Some(bad)).err().map(|e| e.outcome), Some("usage"), "{bad}");
        }
        let defaults = parse_events_query(None).expect("defaults");
        assert_eq!((defaults.after, defaults.wait, defaults.limit), (0, 25, 1000));
    }

    fn offline_app() -> App {
        let db = Db::connect("postgres://nobody@127.0.0.1:1/none").expect("a parsable url");
        let store = ObjectStore::new(&S3Config {
            endpoint: "http://127.0.0.1:1".to_string(),
            bucket: "none".to_string(),
            access_key: "none".to_string(),
            secret_key: "none".to_string(),
        })
        .expect("a store that never connects");
        App::new(db, store, Auth::new(AuthMode::Open))
    }

    async fn cas_outcome(name: &str, body: &str) -> &'static str {
        let who = Principal {
            org: "open".to_string(),
            actor: "anonymous".to_string(),
        };
        match ref_cas(&offline_app(), &who, "p", name, Body::from(body.to_string()), "rid").await {
            Ok(_) => "ok",
            Err(error) => error.outcome,
        }
    }

    #[tokio::test]
    async fn a_bad_body_is_answered_before_a_bad_ref_name_as_i09_orders_the_checks() {
        let valid = json!({"expected": null, "next": hash('a'), "closure": []}).to_string();
        let unknown = json!({"expected": null, "next": null, "closure": [], "merge": true}).to_string();
        let version = json!({"v": 2, "expected": null, "next": null, "closure": []}).to_string();
        assert_eq!(cas_outcome("heads/main", "{not json").await, "usage");
        assert_eq!(cas_outcome("heads/main", &unknown).await, "usage");
        assert_eq!(cas_outcome("heads/main", &version).await, "unsupported-version");
        assert_eq!(cas_outcome("conflicts/c1", &unknown).await, "usage");
        assert_eq!(cas_outcome("heads/main", &valid).await, "ref-name-invalid");
        assert_eq!(cas_outcome("conflicts/c1", &valid).await, "ref-server-owned");
    }

    #[test]
    fn a_missing_body_needs_one_to_ten_thousand_hashes() {
        assert!(parse_missing(json!({"names": []}).to_string().as_bytes()).is_err());
        assert!(parse_missing(json!({"v": 1, "names": [hash('a')]}).to_string().as_bytes()).is_ok());
        assert!(parse_missing(json!({"names": [hash('a')], "x": 1}).to_string().as_bytes()).is_err());
    }
}
