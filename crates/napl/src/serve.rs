//! `napl serve`: the command line's read grammar over local HTTP.
//!
//! The server invents no API. `GET /q` assembles the argv its parameters spell
//! and runs the command line's own verb dispatch in this process, the same
//! registry entry `main` reaches; the invocation's own output bytes are the
//! response body and its exit code decides the status. There is no second
//! grammar, no second evaluation, and no second serialization here, so the
//! response is the command line's answer by construction rather than by a parity
//! promise. Alongside it sit a live change stream and an OpenAPI description
//! generated at compile time from the same route declarations that answer the
//! requests. The server binds the loopback interface and nothing else, and no
//! route writes to the store or the working tree: it is a reader, which is what
//! makes an unauthenticated local port sane.
//!
//! Loopback binding does not stop a web page: a name that resolves to 127.0.0.1
//! reaches the port from a browser. Every request therefore names this server in
//! its `Host` header, and a loopback origin in any `Origin` header, or is
//! refused. What the server answers holds no local-only record.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
use std::time::Duration;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use utoipa::{OpenApi, ToSchema};

use crate::canon::canonical_bytes;
use crate::cli::{
    flag, resolve_workspace, run_cli, usage, usage_json, value, CliResult, CommandSpec, FlagSpec,
    WORKSPACE_FLAG,
};
use crate::disk;
use crate::error::{error, error_payload, OutcomeCode, Result};
use crate::records::{
    NaplCaptureGaps, NaplDecision, NaplDriftFinding, NaplPromptRef, NaplProposal, NaplRecords,
    NaplSubject, NaplSync, NaplVerdict,
};
use crate::source::SOURCE_EXTENSION;
use crate::store_view::ObjectSource;

/// The only interface the server binds. Network exposure is a deliberate act
/// somebody else performs in front of this process, never a default this one
/// takes, so the address is a constant rather than a flag.
pub const BIND_ADDRESS: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The port the server binds when `--port` names none: the operating system
/// assigns one, because a fixed default invites collisions between workspaces
/// and the parent that spawned the server reads the port from the announcement
/// rather than guessing it.
pub const DEFAULT_PORT: u16 = 0;

/// `napl q` over HTTP: the parameters spell an argv and the command line answers.
pub const Q_ROUTE: &str = "/q";

/// The change stream.
pub const EVENTS_ROUTE: &str = "/events";

/// The server's own OpenAPI description.
pub const OPENAPI_ROUTE: &str = "/openapi.json";

/// Every route the server answers, in the order the description lists them.
/// Three in v1, nothing else: an unknown path is a canonical JSON 404.
pub const ROUTES: [&str; 3] = [Q_ROUTE, EVENTS_ROUTE, OPENAPI_ROUTE];

/// The command word `/q` invokes. It is looked up in the derived registry rather
/// than called directly, so the route reaches the verb through the same table
/// `main` dispatches through.
const Q_COMMAND: &str = "q";

/// The host names that reach this server from this machine.
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "[::1]", "localhost"];

/// The port a `Host` header may leave out.
const DEFAULT_HTTP_PORT: u16 = 80;

/// The switch every served reading carries.
const SHAREABLE_SWITCH: &str = "--shareable";

/// The query parameter carrying the expression, required exactly as the command
/// line requires it. It is not defaulted here: a bare `/q` assembles an argv with
/// no operand and the command line refuses it in its own words, teaching `.` as
/// the explicit spelling of identity, because a dump nobody asked for is a
/// context bomb over HTTP exactly as it is in a terminal.
const EXPR_PARAM: &str = "expr";

/// The query parameter spelling `--output`.
const OUTPUT_PARAM: &str = "output";

/// The query parameter spelling `--working-tree`.
const WORKING_TREE_PARAM: &str = "workingTree";

/// The query parameter spelling `--raw-output`.
const RAW_PARAM: &str = "raw";

/// Every parameter `/q` reads, in the order a refusal lists them.
const Q_PARAMS: [&str; 4] = [EXPR_PARAM, OUTPUT_PARAM, WORKING_TREE_PARAM, RAW_PARAM];

/// How often the watcher re-reads the store head and the workspace's prompt
/// bytes. A burst of writes inside one interval coalesces into one observation,
/// which is exactly the guarantee the stream makes: an event says "re-read what
/// you care about", never what changed inside it.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How often an idle stream sends its comment heartbeat, so a proxy between the
/// server and its consumer does not reap a connection that is merely quiet.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// How many events a subscriber may fall behind before the channel drops the
/// oldest. A dropped event costs a consumer nothing it can observe, because
/// every event means the same thing: read again.
const EVENT_BACKLOG: usize = 256;

const SERVE_FLAGS: &[FlagSpec] = &[
    value(
        "--port",
        "the port to bind on the loopback interface, or 0 to let the operating system assign one",
    ),
    WORKSPACE_FLAG,
];

/// The command table the `serve` module contributes to the derived registry.
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "serve",
        example: "napl serve --port 0",
        summary: "serve the workspace over local HTTP, with a spec generated from the server",
        usage: "napl serve [--port <n>] [--workspace <path>]",
        flags: SERVE_FLAGS,
        passthrough: false,
        run: run_serve,
    }]
}

fn run_serve(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let port = match flag(args, "--port")? {
        Some(given) => given.parse::<u16>().map_err(|_| {
            usage(&format!(
                "--port takes a port number from 0 through 65535, not {given:?}"
            ))
        })?,
        None => DEFAULT_PORT,
    };
    serve(cwd, &workspace, port)
}

/// Bind, announce, and serve until a signal ends it.
///
/// The listener is bound before anything else is built, so a port already in use
/// is refused as a usage error with nothing started and nothing announced.
fn serve(cwd: &Path, workspace: &Path, port: u16) -> Result<CliResult> {
    let listener = std::net::TcpListener::bind((BIND_ADDRESS, port))
        .map_err(|e| usage(&format!("cannot bind port {port} on {BIND_ADDRESS}: {e}")))?;
    let bound = listener
        .local_addr()
        .map_err(|e| error(OutcomeCode::IoError, format!("the bound port is unreadable: {e}")))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| error(OutcomeCode::IoError, format!("the listener is unusable: {e}")))?;

    let (events, _) = broadcast::channel::<Value>(EVENT_BACKLOG);
    watch_workspace(workspace.to_path_buf(), events.clone());
    let stopping = Arc::new(watch::channel(false).0);
    let state = ServeState {
        workspace: Arc::new(absolute(cwd, workspace)),
        events,
        stopping: stopping.clone(),
        port: bound,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| error(OutcomeCode::IoError, format!("no runtime: {e}")))?;
    runtime.block_on(async move {
        let adopted = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| error(OutcomeCode::IoError, format!("the listener is unusable: {e}")))?;
        let signalled = until_signalled();
        announce(bound, &state.workspace);
        axum::serve(adopted, router(state))
            .with_graceful_shutdown(async move {
                signalled.await;
                let _ = stopping.send(true);
            })
            .await
            .map_err(|e| error(OutcomeCode::IoError, format!("the server stopped: {e}")))
    })?;

    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}

/// The one line the server prints on success: canonical JSON naming the port it
/// bound and the workspace it is attached to.
///
/// The workspace is absolute here and only here, the one deliberate exception to
/// the no-absolute-paths law, because the announcement's reader is the process
/// that spawned this one and a relative path would be relative to a working
/// directory the parent has no reason to share.
fn announce(port: u16, workspace: &Path) {
    use std::io::Write as _;
    let line = canonical_bytes(&json!({
        "port": port,
        "workspace": workspace.to_string_lossy(),
    }));
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(&line);
    let _ = lock.flush();
}

/// The workspace path as the announcement spells it and as every `/q` invocation
/// names on its command line, anchored to the directory the process was started
/// in rather than to any ambient state.
fn absolute(cwd: &Path, workspace: &Path) -> PathBuf {
    if workspace.is_absolute() {
        return workspace.to_path_buf();
    }
    cwd.join(workspace)
}

/// Resolve when the process is asked to stop. Both signals mean the same thing
/// here: finish the responses in flight and exit cleanly.
///
/// The handlers are installed when this is called, not when the answer is first
/// polled, so a caller can install them before it announces the port. A parent
/// that signals the moment it reads the announcement then reaches the handler
/// instead of the signal's default action, which would end the process
/// uncleanly.
#[cfg(unix)]
fn until_signalled() -> impl std::future::Future<Output = ()> {
    use tokio::signal::unix::{signal, SignalKind};
    let interrupt = signal(SignalKind::interrupt());
    let terminate = signal(SignalKind::terminate());
    async move {
        let Ok(mut interrupt) = interrupt else {
            return;
        };
        match terminate {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = interrupt.recv().await;
            }
        }
    }
}

#[cfg(not(unix))]
async fn until_signalled() {
    let _ = tokio::signal::ctrl_c().await;
}

/// What every handler reads: the workspace it serves, the channel the watcher
/// publishes to, and the flag that goes true when the process is stopping.
///
/// A stream is an in-flight response that never ends on its own, so without a
/// stopping flag a graceful shutdown would wait forever on an idle consumer and
/// a signalled server would hang instead of exiting.
#[derive(Clone)]
struct ServeState {
    workspace: Arc<PathBuf>,
    events: broadcast::Sender<Value>,
    stopping: Arc<watch::Sender<bool>>,
    port: u16,
}

fn router(state: ServeState) -> Router {
    Router::new()
        .route(Q_ROUTE, get(get_q))
        .route(EVENTS_ROUTE, get(get_events))
        .route(OPENAPI_ROUTE, get(get_openapi))
        .fallback(unknown_route)
        .layer(middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}

/// Refuse, before any route runs, a request that does not name this server.
async fn admit(State(state): State<ServeState>, request: Request, next: Next) -> Response {
    if admitted(request.headers(), request.uri(), state.port) {
        return next.run(request).await;
    }
    Refusal {
        status: StatusCode::FORBIDDEN,
        body: canonical_bytes(&usage_json(
            None,
            "the Host and Origin of this request do not name this loopback server",
            None,
            None,
        )),
    }
    .into()
}

/// True when the request names a loopback host with the bound port, in its
/// `Host` header and in any authority its target carries, and every `Origin` it
/// carries is a loopback origin.
fn admitted(headers: &HeaderMap, uri: &Uri, port: u16) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = hosts.next();
    if hosts.next().is_some() {
        return false;
    }
    let target = uri.authority().map(|authority| authority.as_str());
    let named: Vec<Option<&str>> = host
        .map(|host| host.to_str().ok())
        .into_iter()
        .chain(target.map(Some))
        .collect();
    !named.is_empty()
        && named
            .into_iter()
            .all(|authority| authority.is_some_and(|authority| names_server(authority, port)))
        && headers
            .get_all(header::ORIGIN)
            .iter()
            .all(|origin| origin.to_str().is_ok_and(loopback_origin))
}

/// A `host` or `host:port` authority split, or `None` when its port is not one.
fn authority_parts(authority: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, Some(port)),
        _ => (authority, None),
    };
    match port {
        Some(port) => Some((host, Some(port.parse().ok()?))),
        None => Some((host, None)),
    }
}

fn loopback(host: &str) -> bool {
    LOOPBACK_HOSTS
        .iter()
        .any(|name| host.eq_ignore_ascii_case(name))
}

fn names_server(authority: &str, port: u16) -> bool {
    authority_parts(authority)
        .is_some_and(|(host, named)| loopback(host) && named.unwrap_or(DEFAULT_HTTP_PORT) == port)
}

fn loopback_origin(origin: &str) -> bool {
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .and_then(authority_parts)
        .is_some_and(|(host, _)| loopback(host))
}

/// The docs envelope's identifying shape, declared so the generated description
/// carries a named type for what an `output=markdown` reading answers with and
/// the SDK's types are generated rather than hand-written.
///
/// Only the envelope's own three fields are declared. What sits inside `modules`
/// is the docs rendering's shape, owned and serialized elsewhere, and restating
/// it here would be the second declaration this server exists to avoid.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct DocsEnvelope {
    /// The envelope contract's version.
    pub docs_version: u32,
    /// The store head the excerpts were read at, or null in a workspace with no
    /// committed head.
    pub head: Option<String>,
    /// One rendered entry per selected module.
    pub modules: Vec<Value>,
}

/// The canonical error object every refusal carries, the same bytes the command
/// line would have written on stderr for the same complaint.
#[derive(ToSchema)]
#[schema(rename_all = "camelCase")]
pub struct CanonicalError {
    /// The contract version the refusal was written under.
    pub contract_version: u32,
    /// The sentence naming what is wrong.
    pub detail: String,
    /// The stable slug for the outcome, `usage` among them.
    pub outcome: String,
}

/// The server's own description, generated from the handler declarations below.
///
/// Nothing here is written twice: the paths, the parameters, and the statuses
/// each route can answer with are the attributes on the functions that answer
/// them, so the spec cannot disagree with the server it describes.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "napl serve",
        version = env!("CARGO_PKG_VERSION"),
        description = "the command line's read grammar over local HTTP, for one napl workspace"
    ),
    paths(get_q, get_events, get_openapi),
    components(schemas(
        CanonicalError,
        DocsEnvelope,
        NaplCaptureGaps,
        NaplDecision,
        NaplDriftFinding,
        NaplPromptRef,
        NaplProposal,
        NaplRecords,
        NaplSubject,
        NaplSync,
        NaplVerdict
    ))
)]
struct ApiDoc;

/// The description as bytes, canonical and therefore byte-stable for a given
/// binary whatever order the generator happened to build it in.
pub fn openapi_bytes() -> Vec<u8> {
    canonical_bytes(&openapi_document())
}

/// The description as a JSON value.
pub fn openapi_document() -> Value {
    serde_json::to_value(ApiDoc::openapi()).unwrap_or(Value::Null)
}

#[utoipa::path(
    get,
    path = "/q",
    operation_id = "q",
    params(
        ("expr" = String, Query, description = "the jq expression, required exactly as napl q requires it: identity is spelled '.'"),
        ("output" = Option<String>, Query, description = "--output: name markdown to read the docs envelope for what the expression selects"),
        ("workingTree" = Option<bool>, Query, description = "--working-tree: read the working tree's prompts instead of the committed records"),
        ("raw" = Option<bool>, Query, description = "--raw-output: emit string results as their raw contents, exactly as jq does")
    ),
    responses(
        (status = 200, description = "the invocation's own output bytes: canonical JSON results, a DocsEnvelope under output=markdown, or raw text under raw=true. The document is read as napl q --shareable reads it, and its state holds the NaplRecords members", body = Value),
        (status = 403, description = "the request's Host or Origin does not name this loopback server", body = CanonicalError),
        (status = 400, description = "the invocation the parameters spell is one the command line refuses", body = CanonicalError),
        (status = 404, description = "the invocation names something that does not exist", body = CanonicalError),
        (status = 500, description = "the invocation failed at runtime", body = CanonicalError)
    )
)]
async fn get_q(
    State(state): State<ServeState>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let workspace = state.workspace.clone();
    let argv = match q_argv(&params, &workspace) {
        Ok(argv) => argv,
        Err(refusal) => return refusal.into(),
    };
    match tokio::task::spawn_blocking(move || invoke(&workspace, &argv)).await {
        Ok(answer) => answer.into(),
        Err(e) => Refusal::from_error(&error(
            OutcomeCode::IoError,
            format!("the invocation did not complete: {e}"),
        ))
        .into(),
    }
}

#[utoipa::path(
    get,
    path = "/events",
    operation_id = "events",
    responses(
        (status = 200, description = "a server-sent-events stream of store and prompt changes", content_type = "text/event-stream"),
        (status = 403, description = "the request's Host or Origin does not name this loopback server", body = CanonicalError)
    )
)]
async fn get_events(
    State(state): State<ServeState>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let mut published = state.events.subscribe();
    let mut stopping = state.stopping.subscribe();
    let (sender, receiver) = mpsc::channel::<std::result::Result<Event, Infallible>>(EVENT_BACKLOG);
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                _ = stopping.changed() => return,
                received = published.recv() => match received {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            };
            if sender
                .send(Ok(Event::default().data(one_line(&event))))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    Sse::new(ReceiverStream::new(receiver)).keep_alive(KeepAlive::new().interval(HEARTBEAT_INTERVAL))
}

#[utoipa::path(
    get,
    path = "/openapi.json",
    operation_id = "openapi",
    responses(
        (status = 200, description = "the server's own OpenAPI 3 description", body = Value),
        (status = 403, description = "the request's Host or Origin does not name this loopback server", body = CanonicalError)
    )
)]
async fn get_openapi() -> Response {
    serve_bytes(StatusCode::OK, openapi_bytes())
}

async fn unknown_route(uri: axum::http::Uri) -> Response {
    let path = uri.path().to_string();
    Refusal {
        status: StatusCode::NOT_FOUND,
        body: canonical_bytes(&usage_json(
            None,
            &format!(
                "unknown route {path:?}: the server answers {}",
                ROUTES.join(", ")
            ),
            Some(&path),
            None,
        )),
    }
    .into()
}

/// The argv one `/q` request spells: the words a terminal invocation of the same
/// reading would carry, in the order the command line's own normalization leaves
/// them, plus `--shareable`.
///
/// A missing expression produces an argv with no operand and an `output` nobody
/// offers rides through verbatim, so each of those is refused by the command
/// line in its own words. Two things the command line would read as something
/// else are settled here: a second `expr` would name an input file, so it is
/// refused, and an expression opening with `-` would read as a flag, so it is
/// passed behind a space.
fn q_argv(
    params: &[(String, String)],
    workspace: &Path,
) -> std::result::Result<Vec<String>, Refusal> {
    let mut operands: Vec<String> = Vec::new();
    let mut flags: Vec<String> = Vec::new();
    for (name, given) in params {
        match name.as_str() {
            EXPR_PARAM => {
                if !operands.is_empty() {
                    return Err(Refusal::usage(
                        "expr is given once: this route reads the workspace and no other input",
                    ));
                }
                let opens_like_a_flag = given.starts_with('-');
                operands.push(if opens_like_a_flag {
                    format!(" {given}")
                } else {
                    given.clone()
                });
            }
            OUTPUT_PARAM => {
                flags.push("--output".to_string());
                flags.push(given.clone());
            }
            WORKING_TREE_PARAM => {
                if switch_is_set(name, given)? {
                    flags.push("--working-tree".to_string());
                }
            }
            RAW_PARAM => {
                if switch_is_set(name, given)? {
                    flags.push("--raw-output".to_string());
                }
            }
            other => {
                return Err(Refusal::usage(&format!(
                    "unknown query parameter {other:?}: this route reads {}",
                    Q_PARAMS.join(", ")
                )))
            }
        }
    }
    let mut argv = vec![Q_COMMAND.to_string()];
    argv.extend(operands);
    argv.extend(flags);
    argv.push(SHAREABLE_SWITCH.to_string());
    argv.push("--workspace".to_string());
    argv.push(workspace.to_string_lossy().into_owned());
    Ok(argv)
}

/// Read a parameter that stands for a command line switch. A switch is present
/// or absent, so the only two readings that have a spelling on the command line
/// are the only two accepted.
fn switch_is_set(name: &str, given: &str) -> std::result::Result<bool, Refusal> {
    match given {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(Refusal::usage(&format!(
            "{name} takes true or false, not {other:?}"
        ))),
    }
}

/// Run one invocation through the command line's own dispatch and answer with
/// what it produced.
///
/// The refusal path is why the invocation's stderr is captured: a command line
/// refusal writes its canonical object to stderr and leaves stdout empty, so the
/// bytes the response owes its caller are on that descriptor and nowhere else.
/// Capturing a process-wide descriptor is a process-wide act, so it is
/// serialized: `/q` reads a workspace, which is what it is here to do slowly and
/// one at a time anyway.
fn invoke(workspace: &Path, argv: &[String]) -> Answer {
    let (result, stderr) = with_captured_stderr(|| run_cli(workspace, argv));
    if result.exit_code == 0 {
        return Answer {
            status: StatusCode::OK,
            body: result.stdout,
        };
    }
    if stderr.is_empty() {
        return Answer::from(Refusal::from_error(&error(
            OutcomeCode::IoError,
            format!(
                "the invocation failed with exit code {} and wrote no refusal to read back",
                result.exit_code
            ),
        )));
    }
    Answer {
        status: refusal_status(&stderr),
        body: stderr,
    }
}

/// The status a refusal answers under: what the command line calls a usage
/// failure is 400, a name that does not exist is 404, and what the command line
/// would call a runtime failure is 500. The reading is of the refusal object the
/// command line wrote, never of a second classification of the request.
fn refusal_status(body: &[u8]) -> StatusCode {
    let refusal: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if refusal["unknown"].is_string() {
        return StatusCode::NOT_FOUND;
    }
    let fault = match refusal["kind"].as_str() {
        Some(kind) => kind,
        None => refusal["outcome"].as_str().unwrap_or_default(),
    };
    match fault {
        "usage" | "expression" | "input" => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// One answered request: the status and the exact bytes.
struct Answer {
    status: StatusCode,
    body: Vec<u8>,
}

impl From<Answer> for Response {
    fn from(answer: Answer) -> Response {
        serve_bytes(answer.status, answer.body)
    }
}

/// A refused request: the status it answers with and the canonical error object
/// the command line would have printed on stderr for the same complaint.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    body: Vec<u8>,
}

impl Refusal {
    /// A request the command line would call a usage error.
    fn usage(detail: &str) -> Refusal {
        Refusal {
            status: StatusCode::BAD_REQUEST,
            body: canonical_bytes(&usage_json(None, detail, None, None)),
        }
    }

    /// A failure the server itself reported, under the status its outcome maps
    /// to: what the command line calls usage is 400 and everything else is a
    /// runtime failure, 500.
    fn from_error(err: &crate::error::CompilerError) -> Refusal {
        let status = match err.code {
            OutcomeCode::Usage => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Refusal {
            status,
            body: canonical_bytes(&error_payload(err, false, false)),
        }
    }
}

impl From<Refusal> for Answer {
    fn from(refusal: Refusal) -> Answer {
        Answer {
            status: refusal.status,
            body: refusal.body,
        }
    }
}

impl From<Refusal> for Response {
    fn from(refusal: Refusal) -> Response {
        serve_bytes(refusal.status, refusal.body)
    }
}

fn serve_bytes(status: StatusCode, body: Vec<u8>) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// The lock that makes redirecting the process's error descriptor safe: only one
/// invocation may hold the descriptor at a time.
#[cfg(unix)]
static STDERR_CAPTURE: Mutex<()> = Mutex::new(());

/// Run something with the process's error descriptor pointed at a file nobody
/// else can see, and answer with what it produced alongside every byte it wrote
/// there.
///
/// The capture file is unlinked the moment it is opened, so the bytes live only
/// on the descriptor and no path is left behind whatever happens next. The
/// redirection is undone by a guard rather than by a straight line, so an
/// invocation that panics mid-capture still hands the process its own error
/// descriptor back instead of leaving it pointed at a file nobody can reach.
#[cfg(unix)]
fn with_captured_stderr<T>(body: impl FnOnce() -> T) -> (T, Vec<u8>) {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::os::unix::io::AsRawFd as _;

    let guard = STDERR_CAPTURE.lock();
    let _held = match guard {
        Ok(held) => held,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(mut sink) = capture_file() else {
        return (body(), Vec::new());
    };
    let descriptor = libc::STDERR_FILENO;
    let saved = unsafe { libc::dup(descriptor) };
    if saved < 0 {
        return (body(), Vec::new());
    }
    let _ = std::io::stderr().flush();
    if unsafe { libc::dup2(sink.as_raw_fd(), descriptor) } < 0 {
        unsafe { libc::close(saved) };
        return (body(), Vec::new());
    }
    let restore = RestoreStderr { descriptor, saved };
    let out = body();
    drop(restore);
    let mut written: Vec<u8> = Vec::new();
    if sink.seek(SeekFrom::Start(0)).is_ok() {
        let _ = sink.read_to_end(&mut written);
    }
    (out, written)
}

/// The saved error descriptor, put back and closed when this value falls out of
/// scope however it falls out of it.
///
/// A dispatch that panics unwinds past every remaining statement, so a restore
/// spelled as one would never run: the process would keep writing its errors into
/// an unlinked file for the rest of its life and the saved descriptor would leak
/// with it. Spelled as a drop, the restore is owed on both paths.
#[cfg(unix)]
struct RestoreStderr {
    descriptor: i32,
    saved: i32,
}

#[cfg(unix)]
impl Drop for RestoreStderr {
    fn drop(&mut self) {
        use std::io::Write as _;
        let _ = std::io::stderr().flush();
        unsafe {
            libc::dup2(self.saved, self.descriptor);
            libc::close(self.saved);
        }
    }
}

/// The invisible file one capture writes into: created under the platform's
/// temporary directory and unlinked before anything is written to it.
#[cfg(unix)]
fn capture_file() -> Option<std::fs::File> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "napl-serve-{}-{}.stderr",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let path = std::env::temp_dir().join(name);
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    let _ = std::fs::remove_file(&path);
    Some(file)
}

/// Where the process's error descriptor cannot be redirected, an invocation
/// still runs and still answers; only the refusal bytes are unavailable, and an
/// unavailable refusal is reported as one rather than invented.
#[cfg(not(unix))]
fn with_captured_stderr<T>(body: impl FnOnce() -> T) -> (T, Vec<u8>) {
    (body(), Vec::new())
}

/// One event as the stream spells it: canonical JSON on a single line, because
/// a newline inside an event's data field would end the event.
fn one_line(event: &Value) -> String {
    String::from_utf8_lossy(&canonical_bytes(event))
        .trim_end_matches('\n')
        .to_string()
}

/// Watch the store head and the workspace's prompt bytes, publishing one event
/// per observed change.
///
/// Observation is by content, never by timestamp, and on its own thread rather
/// than the request runtime, so a rewrite that leaves the bytes identical
/// publishes nothing and a slow filesystem never stalls a response.
fn watch_workspace(workspace: PathBuf, events: broadcast::Sender<Value>) {
    std::thread::spawn(move || {
        let mut head = current_head(&workspace);
        let mut prompts = prompt_digests(&workspace);
        loop {
            std::thread::sleep(POLL_INTERVAL);
            let seen_head = current_head(&workspace);
            if seen_head != head {
                head = seen_head;
                let _ = events.send(json!({
                    "head": head,
                    "kind": "store",
                }));
            }
            let seen_prompts = prompt_digests(&workspace);
            if seen_prompts != prompts {
                for path in changed_prompts(&prompts, &seen_prompts) {
                    let _ = events.send(json!({
                        "kind": "prompt",
                        "promptPath": path,
                    }));
                }
                prompts = seen_prompts;
            }
        }
    });
}

/// The store's current head, or `None` when the store has none or cannot be
/// read. An unreadable store is not a reason to stop watching a workspace that
/// may be mid-write.
fn current_head(workspace: &Path) -> Option<String> {
    disk::open(workspace).head().ok().flatten()
}

/// Every prompt file in the workspace by its workspace-relative path, with the
/// content digest that decides whether it changed.
fn prompt_digests(workspace: &Path) -> BTreeMap<String, String> {
    let mut digests: BTreeMap<String, String> = BTreeMap::new();
    collect_prompts(workspace, workspace, &mut digests);
    digests
}

fn collect_prompts(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if path.is_dir() {
            if name.starts_with('.') || name == "node_modules" || name == "target" {
                continue;
            }
            collect_prompts(root, &path, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some(SOURCE_EXTENSION) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let key = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        out.insert(key, digest(&bytes));
    }
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let mut out = String::new();
    for byte in hasher.finalize() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The prompt paths whose bytes differ between two observations, including the
/// ones that appeared and the ones that went away.
fn changed_prompts(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut changed: Vec<String> = Vec::new();
    for (path, digest) in after {
        if before.get(path) != Some(digest) {
            changed.push(path.clone());
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            changed.push(path.clone());
        }
    }
    changed.sort();
    changed.dedup();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, given)| ((*name).to_string(), (*given).to_string()))
            .collect()
    }

    #[test]
    fn the_description_names_exactly_the_routes_the_router_answers() {
        let document = openapi_document();
        let mut described: Vec<String> = document["paths"]
            .as_object()
            .expect("the description carries paths")
            .keys()
            .cloned()
            .collect();
        described.sort();
        let mut answered: Vec<String> = ROUTES.iter().map(|route| route.to_string()).collect();
        answered.sort();
        assert_eq!(
            described, answered,
            "the generated description and the router disagree about the routes"
        );
    }

    #[test]
    fn the_description_carries_the_toolchain_version() {
        assert_eq!(
            openapi_document()["info"]["version"],
            json!(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn the_description_is_byte_stable_within_one_binary() {
        assert_eq!(openapi_bytes(), openapi_bytes());
    }

    #[test]
    fn the_description_names_the_envelope_the_markdown_reading_answers_with() {
        let document = openapi_document();
        let envelope = &document["components"]["schemas"]["DocsEnvelope"]["properties"];
        assert!(envelope["docsVersion"].is_object(), "{envelope}");
        assert!(envelope["head"].is_object(), "{envelope}");
        assert!(envelope["modules"].is_object(), "{envelope}");
    }

    #[test]
    fn the_parameters_spell_the_words_a_terminal_invocation_carries() {
        let argv = q_argv(
            &params(&[
                ("expr", ".modules[0].name"),
                ("raw", "true"),
                ("workingTree", "false"),
            ]),
            Path::new("/w"),
        )
        .expect("the parameters spell an invocation");
        assert_eq!(
            argv,
            vec![
                "q".to_string(),
                ".modules[0].name".to_string(),
                "--raw-output".to_string(),
                "--shareable".to_string(),
                "--workspace".to_string(),
                "/w".to_string(),
            ]
        );
    }

    #[test]
    fn a_bare_request_spells_an_invocation_with_no_expression_rather_than_identity() {
        let argv = q_argv(&[], Path::new("/w")).expect("a bare request still spells an invocation");
        assert_eq!(
            argv,
            vec![
                "q".to_string(),
                "--shareable".to_string(),
                "--workspace".to_string(),
                "/w".to_string()
            ],
            "the route defaults no expression: the command line teaches the explicit dot"
        );
    }

    #[test]
    fn a_second_expression_is_refused_and_a_dash_never_reads_as_a_flag() {
        let refusal = q_argv(
            &params(&[("expr", "."), ("expr", "/etc/hosts")]),
            Path::new("/w"),
        )
        .expect_err("a second expression would name a file");
        assert_eq!(refusal.status, StatusCode::BAD_REQUEST);
        let argv = q_argv(&params(&[("expr", "--workspace")]), Path::new("/w"))
            .expect("the expression is passed as an operand");
        assert_eq!(argv[1], " --workspace");
    }

    #[test]
    fn only_a_loopback_host_with_the_bound_port_and_a_loopback_origin_are_admitted() {
        let admit = |pairs: &[(&str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, given) in pairs {
                headers.append(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                    given.parse().expect("a header value"),
                );
            }
            admitted(&headers, &Uri::from_static("/q"), 4700)
        };
        for host in [
            "127.0.0.1:4700",
            "[::1]:4700",
            "localhost:4700",
            "LocalHost:4700",
        ] {
            assert!(admit(&[("host", host)]), "{host}");
        }
        for host in [
            "127.0.0.1",
            "127.0.0.1:4701",
            "evil.test:4700",
            "::1:4700",
            "[::1]",
        ] {
            assert!(!admit(&[("host", host)]), "{host}");
        }
        assert!(!admit(&[]));
        assert!(!admit(&[
            ("host", "localhost:4700"),
            ("host", "evil.test:4700")
        ]));
        let local = ("host", "localhost:4700");
        for origin in [
            "http://localhost:4700",
            "http://127.0.0.1:3000",
            "https://[::1]",
        ] {
            assert!(admit(&[local, ("origin", origin)]), "{origin}");
        }
        for origin in [
            "null",
            "http://evil.test",
            "http://localhost.evil.test",
            "file://",
        ] {
            assert!(!admit(&[local, ("origin", origin)]), "{origin}");
        }
        assert!(!admitted(
            &HeaderMap::from_iter([(header::HOST, "localhost:4700".parse().unwrap())]),
            &Uri::from_static("http://evil.test:4700/q"),
            4700
        ));
    }

    #[test]
    fn an_undeclared_query_parameter_is_refused_as_a_usage_error() {
        let refusal = q_argv(&params(&[("module", "leaf")]), Path::new("/w"))
            .expect_err("this route reads no module parameter");
        assert_eq!(refusal.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_refusal_is_read_for_its_status_rather_than_the_request_reclassified() {
        let usage = canonical_bytes(&json!({"kind": "usage", "outcome": "query-error"}));
        let expression = canonical_bytes(&json!({"kind": "expression", "outcome": "query-error"}));
        let runtime = canonical_bytes(&json!({"kind": "runtime", "outcome": "query-error"}));
        let missing = canonical_bytes(&json!({"outcome": "usage", "unknown": "/nope"}));
        assert_eq!(refusal_status(&usage), StatusCode::BAD_REQUEST);
        assert_eq!(refusal_status(&expression), StatusCode::BAD_REQUEST);
        assert_eq!(refusal_status(&runtime), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(refusal_status(&missing), StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_prompt_whose_bytes_did_not_change_is_not_a_change() {
        let before = BTreeMap::from([("a.napl".to_string(), "one".to_string())]);
        let after = BTreeMap::from([
            ("a.napl".to_string(), "one".to_string()),
            ("b.napl".to_string(), "two".to_string()),
        ]);
        assert_eq!(changed_prompts(&before, &after), vec!["b.napl".to_string()]);
        assert_eq!(changed_prompts(&after, &before), vec!["b.napl".to_string()]);
    }

    /// Write straight at the descriptor the capture redirects. The test harness
    /// intercepts `eprint!` above the descriptor, so a macro would prove nothing
    /// about the thing under test; a served refusal reaches the descriptor, and so
    /// does this.
    #[cfg(unix)]
    fn write_to_stderr_descriptor(bytes: &[u8]) {
        let written =
            unsafe { libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(written, bytes.len() as isize, "the descriptor takes the whole write");
    }

    /// What file the process's error descriptor currently names, as the pair the
    /// filesystem identifies a file by. The capture file is unlinked, so a
    /// descriptor left pointing at one reads as a different pair than the
    /// descriptor the process was started with.
    #[cfg(unix)]
    fn stderr_identity() -> (libc::dev_t, libc::ino_t) {
        unsafe {
            let mut info: libc::stat = std::mem::zeroed();
            assert_eq!(libc::fstat(libc::STDERR_FILENO, &mut info), 0);
            (info.st_dev, info.st_ino)
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_panicking_invocation_leaves_the_error_descriptor_and_the_next_capture_intact() {
        let before = stderr_identity();
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = std::panic::catch_unwind(|| {
            with_captured_stderr(|| panic!("the dispatch fails while the descriptor is redirected"))
        });
        std::panic::set_hook(hook);
        assert!(outcome.is_err(), "the panic propagates rather than being swallowed");
        assert_eq!(
            stderr_identity(),
            before,
            "the process keeps the error descriptor it started with"
        );

        let (out, written) = with_captured_stderr(|| {
            write_to_stderr_descriptor(b"the refusal after the panic");
            7u32
        });
        assert_eq!(out, 7);
        assert_eq!(String::from_utf8_lossy(&written), "the refusal after the panic");
        assert_eq!(stderr_identity(), before, "and keeps it after the next capture too");
    }
}
